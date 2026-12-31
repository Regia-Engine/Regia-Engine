# `regia setup` and `regia licence` (agents)

`regia setup` plans and runs the steps that install Regia Engine on a machine, one consent at a time, and records what
it did in a state file; `regia licence` reads the release licence. This page is their reference for an AI assistant
(spec 125 §§ 6.3 to 6.5 and § 8; ADR-10187, ADR-10330, ADR-10811). The flow an assistant follows with the user, its
questions and its rules are on [Onboarding: setting Regia up (agents)](onboarding.md) and in the user `AGENTS.md`;
this page never overrides them. `regia setup` never runs an administrator command and never accepts a licence: it
prints those for the user to run. Use `regia setup connect` (or the `connect` step) to write or remove the project's
MCP entry and `.regia/agent.toml` permissions profile.

## The plan

`regia setup --plan --json` (schema 1) changes nothing:

```json,ignore
{
  "schema": 1, "kind": "regia_setup_plan", "engine_version": "0.9.0", "host": "linux-x86_64",
  "answers": {"install_from": "release", "targets": ["desktop"], "mode": "copilot", "template": "first_person"},
  "steps": [
    {"id": "licence", "state": "done", "consent": "user_only", "admin": false,
     "summary": "Licence MPL-2.0 needs no acceptance", "download_bytes": 0, "disk_bytes": 0},
    {"id": "rust_toolchain", "state": "todo", "consent": "download", "admin": false,
     "summary": "Rust 1.99.0 with rustfmt, clippy, rust-src", "source": "https://static.rust-lang.org",
     "download_bytes": 312000000, "disk_bytes": 1350000000, "depends_on": []}
  ],
  "totals": {"download_bytes": 1120000000, "disk_bytes": 9800000000, "admin_steps": 1, "needs_user": []}
}
```

`state` is `done`, `todo`, `skipped` (not needed for these answers) or `blocked` (`blocked_by` names the step it
waits for). Every `admin` step has a `user_command` and a `why`. `download_bytes` and `disk_bytes` are `null` only
when no source states them (a package manager decides). `totals` compares the disk needed with each volume's free
space and adds `disk_short` when a volume is short.

The steps, in plan order: `licence`, `system_packages`, `diagnostic_tools`, `gpu_driver`, `windows_build_tools`,
`xcode_clt`, `rust_toolchain`, `engine_archive`, `build_tools`, `path`, the Android steps (`android_sdk`,
`platform_tools`, `android_ndk`, `jdk`, `gradle`, `cargo_ndk`, `android_targets`), `windows_cross`, `deck`,
`editor_prefs`, `project`, `warm_build`, `connect` and `verify`.

### The steps this version runs

`regia setup` plans the steps below (the plan leaves out the ones that do not exist on the OS; `targets`, `mode` and
`install_from` mark the others `skipped`).

| Id | OS | Consent | Admin | Done when | What `run` does |
|---|---|---|---|---|---|
| `licence` | all | `user_only` | no | the release has no `licence.ron`, its `requires_acceptance` is false (Regia Engine's own MPL-2.0 descriptor), or the state file's license record has its `sha256` | never runs: reports `done`, or `needs_user` with `<regia> licence accept` for a release that asks for acceptance |
| `system_packages` | Linux, FreeBSD | `admin` | yes | `cc --version` and `pkg-config --exists alsa libudev dbus-1 xkbcommon wayland-client` (FreeBSD: `alsa xkbcommon wayland-client`) succeed | never runs: prints the distribution's command ([Installing Regia Engine](../start/install.md) § 2, the same table) |
| `diagnostic_tools` | Linux, FreeBSD | `admin` | yes | `vulkaninfo --summary` and `spirv-val --version` succeed (optional) | never runs: prints the command |
| `gpu_driver` | all | `admin` | yes | a hardware adapter answers (doctor's `host` section; optional) | never runs: names the driver page |
| `windows_build_tools` | Windows | `admin` | yes | `vswhere` finds the C++ build tools | never runs: prints the installer command |
| `xcode_clt` | macOS | `admin` | yes | `xcode-select -p` succeeds | never runs: prints `xcode-select --install` |
| `rust_toolchain` | all | `download` | no | rustup has the pinned toolchain and every target `rust-toolchain.toml` lists plus the `targets` answer's; or a distribution `rustc` of the pinned version (desktop only) | installs rustup at user level when there is neither (from `rustup-init` checked against its `.sha256`, `--no-modify-path`), then `rustup toolchain install <pin> --profile minimal` with the components and targets |
| `engine_archive` | all | `download` | no | the engine folder has the source and `bin/regia` | verifies local archives by BLAKE3+size (deleting mismatches), downloads `regia-release-hashes.txt` and missing archives from `REGIA_RELEASE_BASE_URL` when set, refuses a non-empty folder (`engine_dir_not_empty`), unpacks into a sibling staging folder and checks version match (`engine_version_mismatch`) before committing atomically (rolling back cleanly on failure); without archives or `REGIA_RELEASE_BASE_URL`, reports `archive_no_tools_for_host` |
| `build_tools` | all | `download` | no | `regia` and `regia-editor` are in the target's `release/` folder | `cargo build --release -p regia_cli -p regia_editor` in the engine folder |
| `path` | all | `write_outside` | no | the tools folder is on `PATH`, in the shell profile, or in the Windows user `Path` | bash (`~/.bashrc`, macOS `~/.bash_profile`), zsh (`$ZDOTDIR/.zshrc`), fish (`~/.config/fish/conf.d/regia.fish`): one line ending in `# added by regia setup`; Windows: updates the user `Path` via PowerShell without elevation (`REGIA_SETUP_NEW_PATH` on the run path; the printed command is `-EncodedCommand` so a quote in the directory is data), and a failed read of that Path is `setup_step_failed` (it does not write Path); other shells: `path_profile_unknown` with the line to add |
| `android_sdk` | all | `download` | no | `ANDROID_HOME` / `ANDROID_SDK_ROOT` (or default user Android SDK folder) holds `cmdline-tools` or `platforms` | downloads and SHA-256 verifies Android SDK command-line tools from `REGIA_TOOLCHAIN_BASE_URL` / `REGIA_ANDROID_SDK_URL` (sidecar `<archive>.sha256`) or from the Google URL when `REGIA_ANDROID_SDK_SHA256` is set (Google does not publish a SHA-256 sidecar; without a digest or a mirror the step is `download_failed` and downloads nothing), then unpacks safely into `<sdk>/cmdline-tools/latest` through an atomic stage with rollback |
| `platform_tools`, `android_ndk` | all | `download` | no | the doctor's Android checks | runs `sdkmanager` (from `ANDROID_HOME`, the managed SDK folder, or `PATH`) to install `platform-tools` or `ndk;27.0.12077973`, passing managed `JAVA_HOME` when needed; reports `setup_step_manual` only when `sdkmanager` is absent |
| `jdk`, `gradle` | all | `download` | no | `java` (17+) / `gradle` answer on `PATH` or in the user-level managed tools folder | JDK 21: with no `REGIA_JDK_URL` and no `REGIA_TOOLCHAIN_BASE_URL`, reads the Adoptium assets list (the `link`, `name` and `checksum` fields of its `package` object) and downloads that archive; an explicit URL or mirror still uses that file plus `REGIA_JDK_SHA256` or a `.sha256` sidecar. Gradle: vendor URL or mirror, SHA-256 sidecar or `REGIA_GRADLE_SHA256`. Both unpack into `<tools>/jdk` and `<tools>/gradle` through an atomic stage with rollback |
| `cargo_ndk` | all | `download` | no | `cargo ndk --version` | `cargo install cargo-ndk --locked` |
| `android_targets` | all | `download` | no | rustup lists both Android targets | `rustup target add` (blocked without rustup) |
| `windows_cross` | Linux | `download` | no | `cargo xwin` and `clang-cl` answer | `cargo install cargo-xwin --locked`; clang-cl is the user's package command |
| `deck` | Linux | `download` | no | `cargo zigbuild` and `zig` answer (on `PATH` or in the user-level managed tools folder) | `cargo install cargo-zigbuild --locked`, then Zig 0.14.1: with no `REGIA_ZIG_URL` and no `REGIA_TOOLCHAIN_BASE_URL`, reads `https://ziglang.org/download/index.json` and downloads the `{arch}-{os}` tarball (its `shasum`); a mirror still uses `zig-{os}-{arch}-0.14.1.tar.gz` (`.zip` on Windows) plus a `.sha256` sidecar or `REGIA_ZIG_SHA256`. Unpacks into `<tools>/zig` through an atomic stage with rollback |
| `editor_prefs` | all | `none` | no | `editor_prefs.ron` is absent or has a valid `"render.quality_tier"` key (`auto` by default) | resets an invalid `"render.quality_tier"` key back to `auto` while keeping other keys |
| `project` | all | `none` | no | `<projects_dir>/<crate name>/Regia.toml` exists | `<regia> new <name> --template <t> --path <projects_dir> --engine-source path:<engine_dir>` |
| `warm_build` | all | `download` (`none` once `build_tools` ran) | no | the state file records it for this project and the launcher binary `regia run` starts is in cargo's target folder (`CARGO_TARGET_DIR`, then `CARGO_BUILD_TARGET_DIR`, else the project's `target/`; the target folder itself for a project without `launcher/`) | `cargo build` in the project (the workspace, for the editor), then `cargo build --manifest-path <project>/Cargo.toml -p <launcher>`: exactly what `regia run` builds |
| `connect` | all | `write_outside` | no | `mode` is `local` (skipped), or the project's `.mcp.json` and `.regia/agent.toml` match `client` and `mode` | merges `"regia"` into `<project>/.mcp.json` byte-preserving sibling servers (`claude-code`) or prints the snippet (`generic-stdio` / `generic-http`), and writes `.regia/agent.toml` for `copilot` or `orchestrate` |
| `verify` | all | `none` | no | the state file records it for this project | `regia doctor`, the launcher build of `warm_build` (in the foreground; a no-op when warm), then `regia run` (under `xvfb-run` without a display), `agent.hello` (retried), `play.wait_until` the template's ready condition (First Person: the gate), `seeing.screenshot` (not one flat color), `quit.request`; see [The verify step](#the-verify-step) |

A step also waits (`blocked`) for the steps it builds on: `build_tools` for the prerequisites and `rust_toolchain`;
`project` for an engine folder (`engine_archive` on the release path; `blocked_by: "engine_dir"` when the source is missing); `warm_build` for `rust_toolchain` and `project`;
`verify` for `warm_build`; the cross tools for `rust_toolchain`. For a release whose licence asks for acceptance,
every step except `licence`, `rust_toolchain`, `build_tools` and `engine_archive` is `blocked` by `licence` until the
user accepts it; Regia Engine's own MPL-2.0 release asks for none, so `licence` is `done` from the start.

### Plan keys

| Key | Meaning |
|---|---|
| `schema`, `kind` | `1`, `"regia_setup_plan"` |
| `engine_version`, `host`, `regia_path` | the engine version, `<os>-<arch>`, the absolute path of this `regia` |
| `answers` | the answers in force (saved, `--answer key=value` for one call, else defaults) |
| `steps[]` | `id`, `state`, `consent`, `admin`, `summary`, `download_bytes`, `disk_bytes`, `depends_on`; when they apply: `blocked_by`, `user_command` (absolute paths for `regia`), `why`, `source`, `code`, `fix`, `estimate` (sizes from the documented tables below), `optional` (nothing waits for it; not in `needs_user`), `volume` (the folder whose disk the bytes land on) |
| `totals` | `download_bytes`, `disk_bytes` (of the `todo` and `blocked` steps), `admin_steps`, `needs_user` (the user's own steps that are not done), `disk_short[]` (`{code: "disk_short", volume, needed_bytes, free_bytes, missing_bytes}`) |

Size tables (`estimate: true`): rustup's channel manifest states hashes but not sizes, so `rust_toolchain` uses
the pinned toolchain's measured sizes: about 140 MB to download and 720 MB on disk for the host toolchain with the
`minimal` profile and `rustfmt`, `clippy`, `rust-src`, plus about 30 MB and 155 MB for each further target (Rust
1.99.0 on x86_64 Linux: the engine's four-target toolchain file comes to about 225 MB and 1.15 GB). The
engine's `rust-toolchain.toml` lists the Linux, Windows and two Android targets, and rustup installs every target it
lists, so the plan counts them all. `build_tools` and a first `warm_build` estimate 350 KB per crate of `Cargo.lock`
from crates.io, and about 9 GB (release tools) and 6 GB (a first debug build of a template) on disk.

### Running steps

`regia setup run [--steps a,b] [--yes] [--json] [--answer key=value]`:

- With `--steps`, the named steps run in plan order; a `done` step reports `done` (with `"already": true`) and does
  nothing; the first failure stops the run. Without `--steps`, only the `todo` steps whose consent class is `none`
  run.
- Naming an `admin` step runs and probes nothing: it reports `needs_user` with the step's `user_command` and exits 3.
  Naming `licence` reports `done` when no acceptance is needed, else `needs_user` (exit 3).
- A `download` or `write_outside` step needs `--yes` (the user agreed) or, on a terminal, a typed `y`; otherwise it
  reports `needs_user` with `setup_needs_user` and exits 3.
- Before anything runs, the selected steps' disk bytes are compared with each volume's free space; a shortfall stops
  the run with `download_no_space`.
- Every child process gets `RUSTUP_AUTO_INSTALL=0`, and goes through one spawner that refuses, by program name and
  argument pattern (an absolute path does not get past it): `sudo`, `su`, `doas`, `pkexec`, `run0`, `runas`, `gsudo`,
  the Windows `sudo.exe`, `winget`, `msiexec`, the Visual Studio installers (`vs_*`), `osascript ... with
  administrator privileges`, PowerShell `Start-Process` / `-Verb RunAs`, `xdotool`, `ydotool`, and a shell or `env`
  that would run one of them (`setup_admin_refused`).
- Downloads go to `<file>.part`, resume when the server allows, and are checked before use: Regia's archives by
  BLAKE3 and size from `regia-release-hashes.txt`, `rustup-init` by its published SHA-256. A file that fails is
  deleted (`download_hash_mismatch`).

`--json` prints one line per event: `{"step": "<id>", "event": "start|done|skipped|failed|needs_user", ...}` with
`summary`, `consent` (start), `result` and `already` (done), `code`, `message`, `fix`, `blocked_by` (failed),
`user_command` (needs_user); the last line is `{"event": "end", "exit": <code>, "needs_user": [...]}`.

#### The verify step

- Where cargo builds follows one rule for every step (the tools' folder of `build_tools`, the warm build's check):
  `CARGO_TARGET_DIR` (relative to the folder cargo runs in), then `CARGO_BUILD_TARGET_DIR`, else `target/` there. A
  user-wide `CARGO_TARGET_DIR` therefore counts for `warm_build`, and `verify` is not blocked by it. A `build.target-dir`
  in a cargo config file is not read.
- Before it starts the game, `verify` builds the launcher exactly as `regia run` does (same package, features and
  profile), in the foreground; its `agent.hello` attempts (90, two seconds apart) count the game's start only, never
  a compile. A launcher that does not build fails with `verify_sample_failed` naming the cargo command.
- The game runs in its own process group (Unix) or job object (Windows); its output (`regia run`'s, cargo's and the
  game's) goes to `<project>/.regia/setup-verify.log`, written fresh each run and named in every `verify_sample_failed`
  fix.
- A game that exits before it answers ends the attempts at once (`verify_sample_failed`: "the game exited before it
  answered agent.hello").
- Agent calls, the doctor's report and `regia new`'s output are captured, never printed (a captured command that
  fails puts its error text into the `setup_step_failed` message): with `--json` stdout carries setup's events only,
  and `play.wait_until` is judged by its answer's `satisfied` field. A ready condition the game does not reach names
  the game's answer in the message.
- Every way `verify` ends stops the game and everything it started (`regia run`, cargo, the game, `Xvfb`): a game that
  answered gets `quit.request` and a minute to exit; then, or at once when it never answered, its process group gets
  `SIGTERM`, five seconds, then `SIGKILL` (Windows: the job object is closed). The first Ctrl-C, `SIGTERM` or `SIGHUP`
  during `verify` stops the game the same way and fails the step with `setup_interrupted`; a second one ends `regia
  setup` at once (exit 130). A `regia setup` killed with `SIGKILL` cannot clean up: on Linux the process it started
  gets the parent-death signal, but what that process started is left.
- A step blocked by one the state file records as `done`, whose result is gone (a cleaned target folder, a changed
  `CARGO_TARGET_DIR`), says so in its `fix` ("ran before, but its result is gone") instead of "run it first"; the
  plan's `summary` of that step names the missing file.

`regia setup status [--json]` prints the state file (`{"schema": 1, "kind": "regia_setup_status", "path", "exists",
"state"}`). `regia setup answers set key=value ...` saves answers (exit 2 with `setup_answer_invalid` for an unknown
key or value); `regia setup answers get [key] [--json]` prints the answers in force and which are saved.
`regia new --list-templates --json` prints `{"schema": 1, "templates": [{"id", "description", "dimension", "gameplay",
"gallery", "thumbnail"}]}` for the template question: `dimension` is `"2d"` or `"3d"`, `gameplay` the variants the
template can create (`"visual"`, `"rust"`, default first), `gallery` whether it is in the gallery's main row (`false`:
under "More"), `thumbnail` the image path inside the template folder. The rows come from each template's
`template.ron` (`docs/formats/template-ron.md`); an alias such as `first-person` creates the same
project as its id, and an unknown id fails with `template_not_found`.

The release hash list `regia-release-hashes.txt` (looked for in the engine folder and beside `regia`) has one archive
per line, `<size> <sha256> <blake3> <file name>`, `#` comments; `install_from` defaults to `release` when it lists
`regia-tools-<version>-<triple>.tar.gz` (`.zip` on Windows) for the host.

`regia setup run --steps a,b --yes --json` runs the named steps in plan order, skips `done` ones, stops at the first
failure with a `fix`, and prints one JSON line per step event (`{"step": "...", "event": "start|progress|done|failed|needs_user"}`).
It never runs an `admin` step or `licence`: naming one reports `needs_user`. Every downloaded file is checked against
its published hash before use.

Exit codes of `regia setup`: `0` done (or the plan printed), `1` a step failed, `2` usage error, `3` stopped at a step
that needs the user (an administrator command, or a licence that asks for acceptance); `needs_user` lists them.

## The state file

`setup-state.json` in Regia's user configuration folder (the folder of the editor's preferences;
`REGIA_EDITOR_CONFIG_DIR` overrides it; both read it through one resolver), schema 1. Only `regia` writes it, atomically
after every step; read it through `regia setup status --json`. Unknown keys are kept and written back; a file newer
than the reader is refused with `setup_state_newer`.

| Key | Meaning |
|---|---|
| `schema`, `kind` | `1`, `"regia_setup_state"` |
| `regia_path` | the absolute path of the `regia` that last wrote it: call `regia` by it until `PATH` knows it |
| `engine_version` | the version that last wrote it |
| `answers` | the saved answers, by key (`regia new` also reads `engine_dir` to find the engine) |
| `steps` | by step id: `{state: "done" \| "failed" \| "needs_user", at (Unix seconds), result (one line; the project path for `project`, `warm_build`, `verify`), code (failures)}` |
| `licence` | the license record `regia licence accept` writes (`licence_version`, `sha256`, `accepted_at`, `how`, `receipt`) |
| `installed[]` | what setup itself installed or wrote, for uninstall: `{kind, step, path?, value?, at}`; kinds `rustup` (path: the cargo home), `toolchain` (value: the channel), `rust_target`, `cargo_tool` (value: the crate), `profile_line` (path: the profile, value: the line), `windows_user_path` (value: semicolon list), `engine_dir`, `android_sdk`, `android_package`, `jdk`, `gradle`, `zig`, `mcp_entry`, `agent_profile`, `project` |

## Uninstalling

`regia setup uninstall --plan [--json]` lists only what `regia setup` itself installed or wrote (from `setup-state.json`, plus `editor_prefs.ron` and `<user cache>/regia`), each with its `id`, `kind`, `consent`, `summary` and `size_bytes`. Pre-existing user SDKs, toolchains and files not in `setup-state.json` are never listed. `kept` always lists `projects_dir` as `"kept: your projects"` (projects are never deleted). When setup installed `rustup`, `info` lists `rustup self uninstall` (Regia never removes `rustup` itself).

`regia setup uninstall --items a,b --yes [--json]` removes the named items atomically, removing only setup's `PATH` line (or Windows user `Path` entries) and only the `"regia"` entry from `.mcp.json` (preserving sibling servers byte-for-byte), and updates `setup-state.json` after each removal. A failed read of the Windows user Path is `setup_step_failed` and does not write Path. Naming `projects_dir` or `rustup`, or a recorded directory that is a filesystem root or a direct child of one (`/usr`, `C:\Windows`), is refused with `uninstall_item_protected` (exit 2). An `android_package` whose SDK directory still exists is removed only when `sdkmanager` runs; if `sdkmanager` is missing the state entry stays (`setup_step_failed`). Omitting `--yes` off a terminal exits 3 (`setup_needs_user`) without changing anything.

## The licence

The release's licence is described by `licence.ron` (schema 1, at the engine root): `version`, `title`, the SHA-256 of
`LICENSE`, `requires_acceptance`, and the `summary` lines. `LICENSE` is the binding text. Regia Engine is open source
under the Mozilla Public License 2.0 ([Licensing](../user-guide/licensing.md), ADR-10225): its descriptor has
`requires_acceptance: false`, nothing asks anyone to accept it, and a test checks that `sha256` matches `LICENSE`. The
acceptance commands exist for a release whose descriptor asks for one (ADR-10330, ADR-10811). Never accept a licence
for the user: an acceptance is the user's own act. Manage it with `regia licence` ([command reference](../reference/cli.md)):

- `regia licence show [--summary] [--json]` prints the summary or the full text.
- `regia licence status [--json]` reports whether this release needs an acceptance, whether it is accepted and whether
  the recorded hash differs (`changed`).
- `regia licence accept` records `how: "not_required"` without a prompt when `requires_acceptance` is false. For a
  release that asks for acceptance it is interactive only: it runs when stdin and stderr are real terminals, refuses a
  non-interactive pre-answer (a `REGIA_LICENCE_RECORD` in the environment, or piped stdin), asks the user to type
  `I accept` alone, and records `{licence_version, sha256, accepted_at, how: "terminal"}` plus a random `receipt` in the
  state file's `licence` object.
- `regia licence export-record --out FILE` writes the record for a headless machine. Set `REGIA_LICENCE_RECORD=FILE`
  there and a headless editor accepts it when its hash matches (`via: "record_file"`).

A descriptor whose summary is still the placeholder `(owner to write)` is an unapproved release: `regia licence accept`,
`regia licence export-record` and `regia package` refuse it with `licence_placeholder_unapproved`.

## Codes

Find the code in the failed step's event, `regia setup status --json` or the `regia licence` error, then:

| Code | What it means | Fix |
|---|---|---|
| `setup_state_newer` | The state file was written by a newer Regia | Use that Regia, or move the file aside (the user decides) |
| `setup_step_unknown` | `--steps` named a step that does not exist | Take the ids from `regia setup --plan --json` |
| `setup_needs_user` | A step needs the user (license or administrator) | Show its `user_command` and `why`; wait; plan again |
| `setup_admin_refused` | Regia refused to start an elevation tool | Nothing to work around: show the user the printed command |
| `setup_usage` | `--plan` was given with a subcommand | Run `regia setup --plan` on its own |
| `setup_state_unreadable` | The state file is not a setup state document | The user moves it aside; plan again |
| `setup_state_write_failed` | The state file could not be written | Check the configuration folder's permissions |
| `config_dir_unresolved` | No environment variable names the user configuration folder; nothing was written | Set `REGIA_EDITOR_CONFIG_DIR` to a folder and run the command again |
| `config_dir_remote` | The variable that names the folder holds a network, device or verbatim path; nothing was written | Set `REGIA_EDITOR_CONFIG_DIR` to a folder on this computer |
| `setup_step_blocked` | A named step waits for another (`blocked_by`) | Run that step first, or fix what the plan says |
| `setup_step_failed` | A step's command exited with an error | Read its output; fix the cause; run the step again |
| `setup_step_manual` | This version cannot install the item itself | Follow the `fix` (the install page's section); plan again |
| `setup_answer_invalid` | An answer key or value is not valid | Use the keys and values of the answers table |
| `setup_spawn_failed` | A program could not be started | Check it is installed; the plan's `fix` names it |
| `system_packages_distro_unknown` | The distribution is not one the install page lists | Show the user the package list; they install it |
| `rustup_missing` | Cross targets need rustup; a distribution Rust cannot add them | Plan the `rust_toolchain` step with rustup, or keep `targets=desktop` |
| `download_failed` | A download did not complete | Run the step again; twice in a row, tell the user and stop |
| `download_hash_mismatch` | A downloaded file did not match its published hash; it was deleted | Run the step again; if it repeats, stop and tell the user |
| `download_no_space` | A step would not fit on its volume; nothing was downloaded | Free space or choose another folder (`engine_dir`, `projects_dir`) |
| `disk_short` | The plan's disk total exceeds a volume's free space | As `download_no_space`, before running |
| `archive_no_tools_for_host` | No tools archive for this OS and CPU | `regia setup answers set install_from=source` |
| `engine_dir_not_empty` | The engine folder holds other files | Choose an empty or new folder |
| `engine_version_mismatch` | The tools and source archives are different versions | Download both archives of the same release |
| `path_profile_unknown` | No shell profile the `path` step knows | Show the user the printed line to add |
| `connect_client_unknown` | `--client` named an unsupported MCP client | Use `claude-code`, `generic-stdio`, `generic-http`, `codex`, `gemini-cli`, or `vscode` |
| `connect_config_unparsable` | An existing client file is not valid JSON or TOML; nothing was written | Fix the syntax and run `regia setup connect` again |
| `connect_home_unset` | `--scope user` needs a home directory and none is set | Set `USERPROFILE` on Windows or `HOME` elsewhere, or use `--scope project` |
| `connect_scope_invalid` | `--scope` is not `project` or `user` | Use `--scope project` (the default) or `--scope user` |
| `connect_flag_mismatch` | `--vscode-legacy` does not apply to this client or scope, or `--scope user` has no writer for this client | Drop the flag, or pass `--client vscode` with `--scope project` |
| `licence_not_accepted` | No license record for this release | The user runs `regia licence accept` in their terminal |
| `licence_needs_user` | `regia licence accept` was not run by a person at a terminal | The user runs it themselves |
| `licence_changed` | This release's license differs from the accepted one | Show the new summary; the user accepts again |
| `licence_not_found` | No `licence.ron` in any engine folder | Ship `licence.ron` (schema 1) beside `LICENSE` (the MPL-2.0 text) at the engine root |
| `licence_parse_failed` | `licence.ron` or a record file is not a descriptor/record | Ship a valid descriptor; write records with `regia licence export-record` |
| `licence_unreadable` | `licence.ron` exists but cannot be read | Check the engine root's `licence.ron` is readable |
| `licence_placeholder_unapproved` | A release whose `licence.ron` summary is still the placeholder was accepted or packaged | The owner replaces the placeholder summary with the release's real summary |
| `licence_write_failed` | `regia licence export-record --out` could not write the record file | Make the output folder writable with space; retry |
| `verify_sample_failed` | The project did not build or run, did not answer the agent protocol, or did not reach its ready condition | Read the game's output in `<project>/.regia/setup-verify.log` (the `fix` names it) or the first build error; `regia doctor --json --redact` |
| `verify_screenshot_uniform` | The screenshot is one flat color | Check the GPU (`gpu_*` codes); run the game by hand once |
| `setup_interrupted` | Ctrl-C, `SIGTERM` or `SIGHUP` during `verify`; the game and what it started were stopped | Run the verify step again |
| `verify_mcp_failed` | `agent.hello` through `regia mcp` failed | Start a new session in the project and approve the server |
| `gpu_none` | No graphics adapter | The user installs a driver from the page the doctor names |
| `gpu_software_only` | Only a software rasterizer | Works, slowly; the user may install the vendor driver |
| `uninstall_item_unknown` | `regia setup uninstall --items` named an id not in the uninstall plan | Run `regia setup uninstall --plan --json` for the removable item ids |
| `uninstall_item_protected` | `regia setup uninstall --items` named `projects_dir` or `rustup`, or a recorded directory that is a filesystem root or a direct child of one | Projects are never removed; remove rustup yourself with `rustup self uninstall`; roots and their direct children are never deleted |

Every doctor code is on [Toolchain doctor (agents)](doctor.md); the assistant's setup flow is on
[Onboarding: setting Regia up (agents)](onboarding.md).

### Project seat

`regia setup connect --mode local` or `--mode copilot` selects assist; `--mode orchestrate` selects drive.
Connecting refuses `seat_off` without changing an off seat. `--remove` leaves the seat; add `--seat off`
to turn it off as well. `seat_invalid` means the manifest seat or table is malformed; `seat_io` means
its manifest could not be read or written. See [Agent seat](agent-seat.md) for terminal controls,
credential classes and staged review.
