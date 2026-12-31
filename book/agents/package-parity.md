# Package parity

`package.parity` compares one dev access trace with one package access trace.
Call it with read permission. Paths may sit outside the project: the method
only reads the paths you pass. It does not launch a process. `regia package
parity` is the command that can launch both sides.

```json
{"method":"package.parity","params":{"dev_trace":"dev.log","dev_root":".","package_trace":"pkg.log","package_root":"out/pkg"}}
```

## Parameters

- `dev_trace`: access-trace file from the dev run.
- `dev_root`: directory those dev paths are under.
- `package_trace`: access-trace file from the package run.
- `package_root`: extracted package directory.
- `dry_run`: when true, the result is the plan and no file is read. The four
  paths may be omitted.

A trace line is `ok open <path>` or the runtime's debug-quoted form
`ok open "<path>"`. A file is needed only when the dev run opened it under
`dev_root`. The package accounts for it when the package run opened or stat'd
that relative path, or when a cooked entry stands in for the source.

## Result

`ok` is false and `exit_code` is 1 when `missing` is not empty. That is a
successful RPC: the comparison ran, and the gate failed. `missing` lists dev
opens the package did not account for. `drift`, `dieted` and `cooked` are
reported and do not fail the gate. `never_touched` lists package files neither
run touched; that list does not fail the gate. `lines` is the classifier text.
`markdown` is the same report.

A cooked `.gltf` or `.bin` counts as present when the package run read the
cooked entry the bake index names, or when the source file is in the package
and the cook index covers its folder. A `.bin` whose sibling `.gltf` the
package run touched, and which is itself in the package, is cooked. Drift is a
dev file newer than `staged_at` in the package `build-info.toml`. Pass
`--strict-drift` on the command to fail on drift as well. The agent method
does not take that flag.

## Errors

- `parity_bad_params`: a required path is missing and `dry_run` is not true.
- `parity_not_a_directory`: `dev_root` or `package_root` is not a directory.
- `parity_trace_missing`: `dev_trace` or `package_trace` is not an existing file.

A wrong JSON type, including a string `dry_run`, is the protocol `invalid_params`
error. These are the trace mode's own codes.

## Command

`regia package parity` accepts the same four paths for an offline diff, or
`--dev-command` and `--package-command` with `--script`. The command sets
`REGIA_ASSET_TRACE`, `REGIA_PARITY_ROOT` and `REGIA_PARITY_SCRIPT` for each
child. `--report-md` and `--report-json` write the report. `--json` prints one
JSON object. `--classify` reads strace text instead (`--trace`, `--root`,
`--manifest`).

Two command exits are not agent codes: `parity_script_missing` when `--script`
is not a file, and `parity_run_failed` when a child exits non-zero. Both use
process exit 2, as does a `--report-json` or `--report-md` file that cannot be written. Exit 1 is a
missing dev open. Exit 0 is a clean gate.

The original trace mode remains available. The proof modes below capture and compare stills.

## Stills (pixel compare)

`regia package parity --dev-still A.png --package-still B.png` compares two
stills you already captured (for example with `screenshot` on each side of the
scripted path). Repeat the pair for more stills; pairs match in order. Both
images are decoded to RGBA8 and compared pixel by pixel with no tolerance: one
channel of one pixel that differs fails. Stills may be passed alone, or beside
the traces or the two commands; the exit is then the worse of the two checks.
With `--json`, passing stills beside traces or commands prints one JSON object
carrying the trace report and `stills`, with `ok` and `exit_code` set to the
worse result. These flags do not capture stills (ADR-11422, KI-TL-010); `--capture-plan`
below does (ADR-11298).

Two more command codes, also not agent codes:

| Code | Exit | Meaning |
|---|---|---|
| `parity_pixel_mismatch` | 1 | A still pair differs: different dimensions, or at least one differing pixel. The message names the count and the first differing pixel (row-major); `--json` adds `differing_pixels` and `first`, or `dev_size` and `package_size` |
| `parity_still_unreadable` | 2 | A still could not be read or decoded, or `--dev-still` and `--package-still` were not passed the same number of times |

A byte-identical pair always passes. This exact compare is on the command only;
the agent method `package.parity` diffs traces by default, and its `pixels` mode
(below) is the thresholded seven-view proof.

The scripted path is the agent script you pass; a separate play-gate track is
not required.

Validation: `cargo test -p regia_asset --lib package_parity`,
`cargo test -p regia_agent --test package_parity` and
`cargo test -p regia_cli --bin regia ki_tl_010`.

## Pixel proof and capture (ADR-11298)

Read-only offline RPC:

```json
{"method":"package.parity","params":{"mode":"pixels","dev_stills":"captures/dev","package_stills":"captures/package","threshold":0.03}}
```

Both directories must contain `camera-1.png` through `camera-6.png`, plus `chase.png`.
Each pair must have the same dimensions. The metric is mean absolute RGB channel error / 255;
alpha is ignored. An error equal to the threshold passes. Package mean RGB below 8/255 fails
as a near-black capture. Missing, malformed or excessively large PNGs fail closed. No golden
images are read or changed. CLI equivalent:

```
regia package parity --pixels --dev-stills captures/dev --package-stills captures/package
```

For fresh screenshots, supply `--capture-plan plan.json --out NEW_DIR --dev-root PROJECT
--package-root PACKAGE --dev-command COMMAND --package-command COMMAND` instead of still dirs.
The JSON plan is an object with all seven view names; each value is an array of agent calls
`{"method":"camera.set_mode","params":{"mode":"chase"}}`. Use the game's camera methods, `play.step`,
`play.wait_until` and `play.expect` as needed to settle each view. An empty call array captures
the current view. The app answers each call within its default 30 s unless the call passes
`timeout_ms`, and the CLI waits at most 130 s for any one answer. On a slow renderer (lavapipe,
a debug build) give long steps a `timeout_ms` and split them, e.g.
`{"method":"play.step","params":{"frames":4,"timeout_ms":120000}}`. The CLI starts each child in the corresponding root with an isolated agent
folder and redirects HOME, USERPROFILE, APPDATA, LOCALAPPDATA and the XDG directory variables
to that side's output; invokes the calls in order; then calls
`seeing.screenshot` for that view. Both children must expose the agent protocol. A shipping
player without the agent can use a dev proof binary on both trees, with the same tier/preset.
Commands are shell commands; pass only trusted commands and plans. Use `exec`-compatible commands.
Readiness and RPC waits are bounded. Child stdout/stderr stay in the new output directory.
The package logs fail the gate on missing-asset/fallback lines. Partial output is retained for
inspection, and an existing output directory is refused to prevent stale-image passes.

`--system-trace` additionally launches Linux `strace --kill-on-exit -f -y`, from Rust, tracing
open/openat/openat2. This is an external diagnostic executable, not a new crate or a preload
library. It covers direct std/file opens outside AssetServer, resolves relative dirfd opens
from returned descriptor annotations, records project-relative `outside_asset_server`, and
runs the existing trace diff over successful process opens. Write-only opens are excluded;
read/write opens conservatively count as reads. The classification proves opens, not that
bytes were consumed, and does not cover pre-opened inherited descriptors. Missing strace,
ptrace refusal, missing path annotations or an empty trace fail the run. A split open
(`<unfinished ...>` then `<... openat resumed>`) is paired by task id, read from the `PID ` prefix
that `-f -o FILE` writes on every line, from the `[pid N]` prefix of a stderr trace, or as the
single task when a line has no prefix. Without the option,
`file_audit.coverage` is `asset_layer_only` and `bypass_reads_checked` is false; this cannot
prove absence of bypass reads. No LD_PRELOAD, C source or unsafe shim is shipped.
On a Linux host with strace, the ignored test
`live_strace_capture_sees_direct_reads_and_feeds_the_missing_file_gate` (`cargo test -p regia_cli
--bin regia -- --ignored live_strace`) drives the real capture loop under strace: a direct read
must appear in `outside_asset_server`, and removing that file from the package must fail
`access_parity` with it listed as `missing`.

Use `--system-trace` whenever the game reads files with `std::fs` rather than AssetServer. The
`showcase` example reads its whole scene that way: without the option every scene file is
listed under `never_touched` and the access check cannot fail. With it, `outside_asset_server`
lists the scene files. A package missing a file the game reads directly then fails with that
file under `access_parity.missing`, even when all seven views match.

Pixel results contain `ok`, `threshold`, and seven `views` with dimensions, mean RGB error,
package mean RGB and per-view `ok`. Captured runs also include `file_audit`,
`package_log_failures`, and `access_parity` (asset traces by default; process opens with system tracing). The final `ok` combines all
requested checks. CLI exit 0 passes, 1 fails the gate, 2 is bad input or a failed run.

Errors: `parity_bad_params`, `parity_image_missing`, `parity_image_invalid`, `parity_image_size`.
CLI-only failures: `parity_run_failed`, `parity_system_trace_unsupported`,
`parity_system_trace_incomplete`. The RPC never starts a process or captures a new still.

When a capture child exits early, fails or does not quit, the `parity_run_failed` message ends with
the side (`dev` or `package`), the path of that side's `stderr.log` under `--out`, and the log's last
non-empty line, for example
`parity_run_failed: child exited before agent readiness (package log OUT/package/stderr.log; last stderr line: showcase: error[scene_file_missing]: …)`.
A package that cannot start because a file is missing therefore names that file in the error.

## Player forbidden-rule liveness

```json
{"method":"package.parity","params":{"mode":"player","player_bin":"dist/game","dev_bin":"build/dev-game","rules":["--dev-console","regia-cheat-hook"]}}
```

`regia package parity --player-bin PLAYER --dev-bin DEV --forbidden RULES.txt` reads one
literal UTF-8 substring per line (blank lines and `#` comments are ignored). Matching scans raw
bytes, including merged adjacent string literals and nonloaded binary sections. This interface
uses literal patterns, not regex syntax. Every rule must be nonempty and distinct; no rules is
an error. Up to 4096 rules and 512 MiB per binary are accepted. `forbidden_hits` and `dead_rules`
list zero-based rule indices; matched text and binary snippets are never returned. Every rule
absent from DEV is dead, and makes `ok` false even when PLAYER has no forbidden hits. This
prevents renamed or feature-gated rules silently making the audit vacuous. Review dead rules
against the correct dev feature set. `player_rules_invalid` rejects invalid rule lists;
`parity_bad_params` rejects missing/unreadable/oversized binaries.

Captured runs always compare their asset traces as well as pixels. With `--system-trace`, the
process-open traces replace those traces for the missing-file gate; asset-layer traces still
identify which process opens bypassed AssetServer. A trace with no resolved read opens is
incomplete. Capture-plan `play.expect` failures and unsatisfied `play.wait_until` results fail
before taking a screenshot. Captures use `seeing.screenshot {target: "offscreen"}`.

Binary and image proof inputs must be regular files, not symlinks or special files. Compressed
PNG input and decoded output each have a 128 MiB ceiling; the CLI rule file is bounded to
1 MiB. Binary reads reject a length change during the read.

`--timeout-seconds` sets each capture side's readiness and RPC budget (default 900, range
1..=86400). Long waits cannot keep issuing setup calls after that budget. The existing
loopback client's connection handshake is unchanged. Cleanup has a separate bounded wait.
Mixing player, offline-still and capture-plan options is rejected before selecting a proof.

If a forced stop still leaves the owned child alive after the reap budget, the CLI returns
`parity_cleanup_failed` with its PID. Unix cleanup signals only the process group created for
that child, using the shell builtin; it does not require a standalone kill executable.

Fresh captures default to 1280×720. `--width` and `--height` select 1..=4096 pixels per axis,
on both sides. The runner passes those dimensions to `seeing.screenshot` and refuses images
whose decoded dimensions do not match the request. These flags require `--capture-plan`;
offline pairs use the sizes encoded in their PNGs.

The optional external tracer is [strace](https://strace.io/) (LGPL-2.1-or-later executable,
not linked or bundled). Its [user manual](https://man7.org/linux/man-pages/man1/strace.1.html)
defines descriptor-path decoding and kill-on-exit. The runner requests path-only decoding
(`-y`), so character-device annotations from `-yy` cannot be mistaken for part of a filename.
No strace implementation is incorporated.

These environment redirects do not virtualize OS known-folder APIs or a game's custom path
overrides. On native Windows the capture tests check that the child sees the redirected HOME,
APPDATA and LOCALAPPDATA and a plain `C:\…` project folder (never the verbatim `\\?\` form), and
that `--dev-command` / `--package-command` reach cmd.exe as written (`cmd /S /C "<command>"`), so
quoted program paths and quoted `set "VAR=value"` work. Use a proof command that explicitly
selects private settings/cache roots when its application ignores these variables.
The process missing-file gate maps only opens beneath the explicit dev/package roots; other
opens remain in the raw trace for inspection.

`package.parity` counts against the configured heavy-read request budget. Its permission stays
`read`; no process is launched by the protocol handler.
