# Launch standalone and on an Android device (`editor.launch`)

Play-in-editor runs the game inside the editor. A **launch** runs it the way a player does, as its
own process built from the open project (`docs/specs/19-editor.md` § 4, ADR-8980). The Output Log has
a launch bar at its top: pick **Standalone**, **Android device** (and a device) or **External program**, press **Launch
standalone** / **Launch on device** / **External program**, and **Stop launch** ends it. While a launch builds or runs the
bar shows a spinner with the launch id, its state and the pid.

Every line the build, adb or the game writes goes to the Output Log under the target
`regia_editor::launch`, prefixed `[launch <id>]` (filter the log with that text to see one launch),
and to the launch's own tail, which `editor.launch_status` returns.

- **Standalone.** The project is cooked for the host platform (incrementally, the same cook
  `regia run` does), the launcher crate is built with
  `cargo build --manifest-path <project>/Cargo.toml -p <launcher> --message-format=json-render-diagnostics`
  (the binary is the executable cargo reports; `--release` when the editor is set to), and the binary
  runs in the project directory. It starts in the open level: a play copy of the level as the editor
  has it, unsaved edits included, passed in `REGIA_START_LEVEL` and removed when the launch ends.
  Live asset reload is off (`REGIA_ASSET_WATCH=0`); use `regia run --dev` for that.
- **Android.** `adb devices -l` lists the devices; with one usable device it is picked, with several
  you name one. `adb -s <serial> shell getprop ro.product.cpu.abi` reads the device's ABI, and
  `regia package --platform android --profile dev --format apk --json` builds the debug APK (only that
  ABI when `[platforms.android] abis` lists it). Then `adb install -r <apk>`,
  `adb shell am start -n <id>/.RegiaActivity`, `adb shell pidof <id>` and
  `adb logcat --pid <pid>`, which streams the app's log until Stop. The app starts in its packaged
  start level. Before logcat streams, the launch **attaches the agent protocol** to the app through
  its device transport (see "Device transport" below, ADR-8472): the app's agent server listens on the
  port the launch handed it, a host port is forwarded to it, and the host endpoint and token are in
  the launch's agent directory, `<project>/.regia/launch/agent-<id>`. `editor.launch_status` reports
  the host URL as `agent` (ADR-8594), and the editor's remote Outliner and Inspector reach the game on
  the device through it. From outside, point an agent client at that directory (`Client::connect`
  with the `endpoint.json` and `token` there).
- **External program** (ADR-16404). `target` is `external` on a saved profile. The launch does not cook and does not build. It runs `program` with `extra_arguments` as tokens (never a shell), `working_directory` or the open project as the working directory, and the profile's `environment` pairs. The launcher then sets `REGIA_AGENT_DIR` to `<project>/.regia/launch/agent-<id>`, replacing a profile value of that name. The program's stdout and stderr go to the Output Log. Stop kills the process tree and removes that agent directory. Code reload is refused: an external program is not built by the editor.

`adb` is found the way `regia doctor` finds it: `$ANDROID_HOME`, `$ANDROID_SDK_ROOT` or the Android
Studio default SDK's `platform-tools/adb`, else `adb` on `PATH`. The `regia` CLI is `$REGIA_CLI`, the
`regia` next to the editor, or `regia` on `PATH` (as for the Bake runner).

**Stop** (`editor.launch_stop`) kills every child of the launch with its whole process tree and reaps
it before it answers: on Linux and macOS each child leads its own process group and the group is
killed (`killpg`); on Windows the children run in one job object with `KILL_ON_JOB_CLOSE`, and each
child is created suspended and resumed only once it is in the job, so nothing it starts escapes.
Once the launch has sent `am start`, an Android Stop also sends `adb shell am force-stop <id>`, and
logcat ends. A Stop during the build or the install stops cargo, the packager or `adb install` the
same way and force-stops nothing: an app with that id on the device is then an earlier install's,
not this launch's. A Stop during the cook (the first step, which runs inside the editor, not as a child)
ends it at its next source: the source being cooked finishes, nothing after it starts, and the cook keeps what it
cooked (the next incremental cook goes on from there) and skips the terrain, streamed-level and derived-data
passes. The launch ends `stopped` with no build step run. Closing the editor stops the launch too.

The application id (`[project] id`) is checked against the Android package-name grammar before any
adb call: dot-separated segments of ASCII letters, digits and `_`, each starting with a letter, at
least two, no Java keyword (the rule `regia package` applies). `adb shell` joins its arguments into
one command line for the device's `sh`, so an id with anything else (`;`, `$( )`, quotes, spaces) is
refused with `launch_bad_app_id` and never reaches the device.

One launch runs at a time. A finished launch (stopped, exited or failed) stays readable until the
next one starts.

## `editor.launch`

Mutating, permission `build`. Params: `target` (`"standalone"`, the default, `"android"`,
`"ios-simulator"`, `"ios-device"` or `"external"`; the iOS targets on a Mac only, see "iOS Simulator and iOS
device" below), `device` (Android: an adb serial from `editor.launch_devices`; default the only
usable device. iOS: a UDID from `editor.launch_devices` with the same `target`),
`wait` (wait up to 1 s for the launch to run or fail; default false), `timeout_ms` (with `wait`:
at most this long; default and maximum 1000, larger values are clamped), `profiling` (`"off"`,
`"editor_profiler"`, or `"tracy"` — builds with the `tracy` feature and assigns a unique
`TRACY_PORT`; see [Remote profiling](remote-profiling.md)), `debug_overlays` (an
array of `"colliders"`, `"nav_paths"`, `"avoidance"` and `"redraw_regions"`: replaces the launch bar's overlay choice
before the launch, an empty array clears it, absent keeps it; see "Debug overlays" below). Returns
the status plus `pending`.

### Debug overlays

ADR-13225, ADR-13273. The launch bar's **Overlays** toggles (Colliders, Nav paths, Avoidance,
Redraw regions) choose debug
drawing the launched game turns on at startup. The choice is view state of the editor session: never
saved, never on the undo stack, and it stays for the next launch. A launch passes it as one
application argument after the profile's own arguments, `--debug-overlays=colliders,avoidance`
(names sorted in the order colliders, nav_paths, avoidance, redraw_regions); on Android and iOS the argument rides
in the dev-launch payload of the start intent. Separate-process play
(the Net tab's "Separate processes", `editor.pie_net_run start`, `book/agents/pie-net.md`) sets the
environment variable `REGIA_DEBUG_OVERLAYS` (the same comma list)
on every child it spawns.

The game side is `regia_framework::launch_overlays`, which the framework's debug gizmo plugin
installs. At `Startup` it reads `--debug-overlays=<list>` or `--debug-overlays <list>` from the
launch arguments and `REGIA_DEBUG_OVERLAYS`, and enables the matching gizmo groups (and, for
`redraw_regions`, the UI overlay):

| Name | Gizmo group | Draws |
|---|---|---|
| `colliders` | `physics` | Collider outlines. |
| `nav_paths` | `paths` | Each navigation agent's remaining path. |
| `avoidance` | `avoidance` | Every crowd agent (`regia_nav::NavCrowd`, at most 2048): its radius as a flat circle, its velocity and its desired velocity. |
| `redraw_regions` | none (UI) | Each UI subtree the game redraws, outlined in magenta and fading over 12 frames (`regia_ui::redraw_regions::UiRedrawRegions`; `ui.debug_overlay`, `book/agents/ui-debug-overlay.md`). A steady UI draws nothing. |

Unknown names are logged as a warning and skipped; a game built without gizmos (a headless server)
logs and ignores the list. The resource `LaunchOverlays` records what was turned on. A game can
still toggle the groups itself through the gizmo config store.

```json
{ "method": "editor.launch", "params": { "target": "standalone", "debug_overlays": ["colliders", "avoidance"] } }
```

```json
{ "method": "editor.launch", "params": { "target": "android", "device": "TESTPHONE0001H" } }
```

Refusals answer at once. The steps run in the background: the answer is the status with
`pending: true` (state `building`) while the launch has neither run nor ended, and
`editor.launch_status` follows it. The method runs on the editor thread, so `wait` holds the editor
for at most 1 s (ADR-7548): a cook and a cargo build take longer, and then the answer is
`pending: true` as without `wait`. A step that fails within the wait answers its code with the
failed step's last 40 output lines in `data.log_tail` (`editor.launch_status` shows the same error
when it fails later):

```json
{ "code": -32602, "message": "cargo build failed (exit status: 101)",
  "data": { "code": "launch_build_failed", "hint": "fix the build errors in log_tail and launch again",
            "log_tail": ["   Compiling hello v0.1.0", "error[E0425]: cannot find value `speed` in this scope", "..."] } }
```

## `editor.launch_status`

Read-only. Params: `tail` (output lines, default 40, at most 400). Returns
`{ id, target, device, state, running, step, steps, pid, exit_code, artifact, agent, error, lines, log_tail }`:

- `state`: `idle` (no launch yet), `building`, `installing`, `starting`, `running`, `stopped` (by the
  editor), `exited` (the game or logcat ended on its own; `exit_code`), `failed` (`error`).
- `steps`: the steps started, in order: standalone `cook`, `cargo build`, `run`; Android `package`,
  `install`, `start`.
- `pid`: the game's pid, or the app's pid on the device.
- `artifact`: the built binary or APK.
- `agent`: Android, while the device transport's forward is open: the app's agent server's
  forwarded host URL (`ws://127.0.0.1:<host port>`, the same port as `transport.host_port`); `null`
  before the forward opens, after the launch ended, and for standalone launches (the game writes its
  own endpoint into the same directory).
- `error`: `{ code, message, log_tail }` of a failed launch, else `null`.

## `editor.launch_stop`

Mutating, permission `build`. No params. Returns the status plus `stopped` (`false` when nothing was
building or running).

## `editor.launch_devices`

Read-only. Param `target` (optional): `"android"` (the default), `"ios-simulator"` or
`"ios-device"`. Android returns `{ adb, devices: [{ serial, state, model, usable }] }` from
`adb devices -l`; only `usable` devices (state `device`) can be launched on, an `unauthorized` one
needs the prompt on the phone accepted. The iOS targets (a Mac only) return
`{ target, xcrun, devices: [{ udid, model, os, state, usable, simulator }] }`: the available iOS
Simulators (`xcrun simctl list devices available --json`; `state` `booted` or `shutdown`) or the
paired iOS devices (`xcrun devicectl list devices --json-output <temp file>`; `state` `paired`,
`unpaired` or `developer_mode_off`, only `paired` is `usable`). Devices are named by model and UDID
only: a device's own name can hold a person's name, so it is never read or returned.

## Error codes

| Code | When |
|---|---|
| `launch_no_project` | No project is open. |
| `launch_bad_target` | `target` is not `standalone`, `android`, `ios-simulator`, `ios-device` or `external` (`editor.launch_devices`: not `android` or an iOS target). |
| `launch_busy` | A launch is building or running; `editor.launch_stop` first. |
| `launch_no_adb` | adb was not found (no SDK platform-tools, nothing on `PATH`) or did not answer. |
| `launch_no_device` | No usable device is attached, or the named serial is not attached or not authorized. |
| `launch_device_ambiguous` | Several devices are attached and no `device` was named. |
| `launch_no_app_id` | `Regia.toml` has no `[project] id` (the Android application id). |
| `launch_bad_app_id` | `[project] id` is not an Android package name (letters, digits and `_` in dot-separated segments that start with a letter); it would reach the device's shell. |
| `launch_build_failed` | The cook, the cargo build or the APK packaging failed (`log_tail`). |
| `launch_install_failed` | `adb install` failed (`log_tail`). |
| `launch_start_failed` | `am start` refused, the app never showed a pid, or the game binary did not run. |
| `launch_spawn_failed` | A program of the launch (cargo, the CLI, adb) could not be run. |
| `launch_timeout` | Retired (ADR-7548), never answered: `wait` now ends after at most 1 s with `pending: true`. |
| `launch_hook_aborted` | An extension's before-launch hook aborted the launch (ADR-7791); the message names the hook, `log_tail` has its log lines. |
| `ios_needs_macos` | An iOS target on a host that is not a Mac (Xcode builds, signs and installs iOS apps). |
| `ios_no_xcrun` | `xcrun simctl` / `xcrun devicectl` could not run or failed (no Xcode; `regia doctor --platform ios` checks it). |
| `ios_device_agent_unknown` | Logged, not answered: a device app printed no `regia agent listening <addr>:<port>` line within 30 s of its start, so the launch has no `agent` URL; it keeps running. |

## Testing it without a device

`crates/regia_editor/tests/editor_launch.rs` puts a fake `adb`, a fake `regia` CLI, a fake `cargo` and
a fake game (shell scripts in a unique temp dir) first on the launch's `PATH`
(`Launcher::tools.path_env`) with the SDK lookup off (`SdkSource::None`), so no real device or build is
involved: it checks the order devices → package → install → start → logcat, the logcat and game lines
in the Output Log, that Stop ends logcat and the game's process group (their pids are gone), and
`launch_build_failed` with the log tail. Fakes that hold a step (`hold-<step>` files) check that Stop
during the build or the install kills that step's tree and force-stops nothing, that `wait` never
holds the editor while a build runs, and that ids with shell characters are refused with
`launch_bad_app_id` before any adb call. `android_launch_attaches_the_apps_agent_through_adb_forward`
starts a real loopback agent server with the token the launch handed the device, has the fake `adb
forward` answer its port, and calls it through the endpoint the launch wrote (ADR-8594, ADR-8631).

## Pushing asset changes into a standalone launch

While a standalone launch runs, every asset the editor's live cooker rebuilds (textures, meshes,
materials and the other cooked kinds, UI documents, engine shaders) is pushed into the game with
`assets.push` and swapped in place there; the bar shows **pushed N**. The game runs with its own agent
directory (`REGIA_AGENT_DIR=<project>/.regia/launch/agent-<id>`), removed when the launch ends.
`editor.launch_status` adds `pushed`, `push_failed` and `push_error`. See
[Asset push](asset-push.md) (ADR-7836).

## Device screen (Android)

With **Android device** chosen, the launch bar has a **Device screen** row: **Start mirror** shows the
device's screen under the bar, refreshed from `adb -s <serial> exec-out screencap -p` at most twice a
second (nothing is installed on the device; no new dependency). One screenshot takes about 600 ms on
the TEST Pixel 9 Pro (960x2142, measured 2026-11-15), so the picture refreshes about 1.5 times a second
there. A click on the picture taps the device there
(`adb -s <serial> shell input tap <x> <y>` in device pixels). The keyboard path is the **X** and **Y**
fields and **Send tap**. **Stop mirror** ends it. The mirror uses the device of the Android launch, or
the serial the agent names.

`editor.launch { target: "android", mirror: true }` launches and starts the mirror on the launch's
device (the answer adds `mirror` and `mirror_error`; `mirror_android_only` for another target).

`editor.device_mirror { action, device?, interval_ms?, x?, y? }`:

| `action` | Does |
|---|---|
| `status` (default) | `{ running, device, frames, taps, errors, last_error, width, height, interval_ms }`. |
| `start` | Starts (or restarts) the mirror on `device` or the Android launch's device; `interval_ms` 100..=5000 (default 500). |
| `stop` | Stops it; adds `stopped`. |
| `frame` | The status plus the newest screenshot as `png_base64` and its `seq`. |
| `tap` | Taps device pixel (`x`, `y`), which must lie inside the newest frame. |

| Code | When |
|---|---|
| `mirror_bad_action` | `action` is not start, stop, status, frame or tap. |
| `mirror_no_adb` | adb was not found. |
| `mirror_no_device` | No device was named and no Android launch has one. |
| `mirror_not_running` | `tap` or `frame` while the mirror is not running. |
| `mirror_no_frame` | `tap` or `frame` before the first screenshot arrived. |
| `mirror_bad_tap` | `x` or `y` is missing, not a whole number, or outside the newest frame. |
| `mirror_tap_failed` | `adb shell input tap` could not run or failed. |
| `mirror_android_only` | `editor.launch { mirror: true }` with a target other than `android`. |

The mirror shows the panel under the launch bar rather than in a dock tab of its own (a new tab needs
a panel entry in the editor shell; listed for a later wave in ADR-7836).

## Named launch profiles (P-342, ADR-7843)

The launch bar's **Profile** dropdown lists project recipes. **Quick launch** keeps the
original target/device controls. **Launch Profiles** opens a dialog to create, save and
delete recipes. Window → Launch Profiles opens the same dialog. Controls use the editor's
appearance scale and theme; Tab reaches the fields and buttons and Enter activates them.
A name edit followed by Save creates/replaces that exact name; it does not rename another
saved recipe. Delete removes the selected saved name.

`editor.launch_profiles` takes `op` (`list`, the default; `save`; `delete`), `profile`
(the complete object for save), `name` (exact name for delete), and optional `open`
(boolean, shows/hides the dialog). It requires `assets` permission. The result is
`{ format_version: 2, profiles: [...] }`; save and delete atomically replace
`config/launch_profiles.ron`. An absent file lists no recipes. Malformed or future-version
files are refused and never replaced. Names are case-sensitive, unique and at most
128 bytes; at most 256 profiles are supported. `launch_profiles_invalid` describes
invalid fields. No existing content format changes.

```json
{"method":"editor.launch_profiles","params":{"op":"save","profile":{
  "name":"Desktop review","target":"standalone","build_profile":"dev",
  "cook":"incremental","package":false,"device":null,
  "start_level":"levels/review.level.ron","extra_arguments":["--review","two words"]
}}}
```

Recipe fields:

| Field | Meaning |
|---|---|
| `name` | Display name and exact lookup key. |
| `target` | `standalone`, `android`, `external`, `ios-simulator` or `ios-device`. |
| `build_profile` | `dev`, `shipping`, or a project `[profiles.<name>]` build profile. Standalone builds use its base and feature flags; packaged builds use the existing CLI profile resolver. |
| `cook` | `incremental`, `full` or `skip`. Full forces an explicit recook. Skip omits the explicit cook; packaging still cooks required content through the existing CLI. |
| `package` | Standalone: build a directory package before running its binary. False cooks/builds/runs directly. Android: false reuses an installed dev APK (`dev` profile only). iOS requires true. |
| `device` | Android adb serial or iOS UDID, or null for the automatic choice (Android: the only usable device; iOS: see [the iOS section](#ios-simulator-and-ios-device-spec-140--54-adr-10926)). |
| `start_level` | Path under `assets/`, or null to use the current launch behavior. Explicit source levels are retained after Stop. |
| `extra_arguments` | Array of application argument tokens; spaces and shell punctuation remain literal. No shell is used. |
| `program` | Program path when `target` is `external`. 1–4096 bytes, no control characters. Absolute paths are allowed. |
| `working_directory` | Working directory of an external program, or null to use the open project. |
| `environment` | Pairs of `key` and `value` for an external program. At most 64. `key` is `[A-Za-z_][A-Za-z0-9_]*` and is not `REGIA_AGENT_DIR`. The launcher sets `REGIA_AGENT_DIR` after these pairs. Cook and package are stored and ignored for an external target. |

`editor.launch { "profile": "Desktop review" }` re-reads the saved recipe and uses it.
Do not combine `profile` with `target` or `device`; that is `launch_profile_invalid`.
The original call without `profile` remains supported. A desktop package runs from the
published bundle directory. Android now passes `build_profile` to packaging instead of
always using `dev`.

**Android options (ADR-8472):** `start_level` and `extra_arguments` reach the device game in the
launch intent (see "Device transport" below): the game opens that level (read out of the APK's
assets) instead of its packaged startup level, and reads its arguments with
`regia_framework::dev_launch::launch_arguments(world)` (the command line on desktop). Android
package-off profiles require `build_profile: "dev"` and an installed `--no-content` APK that
acknowledges host-served cooked assets (ADR-11360; see Android dev APK reuse below). Other build
profiles return `launch_profile_unsupported` before adb work; use `package: true` for those.

## Device transport (P-301, P-302/P-303 device half, ADR-8472)

An Android launch starts the app with one intent string extra, `regia.dev_launch`, and a value of
only `0-9`, `a-z` and `.` (one plain word on the device shell): `v1`, then `l<hex>` (start level under
`assets/`, UTF-8 as hex), one `a<hex>` per argument, `p<port>` and `t<token>`. The token is made for
this launch only (64 hex digits) and the port is `47800 + id % 100` on the device's loopback. A **dev**
build's agent server binds that port with that token; a shipping build ignores the extra entirely.
Before `am start` the launch reads the device's socket tables (`adb -s <serial> shell cat /proc/net/tcp
/proc/net/tcp6`, ADR-10244): when something on the device already listens on that port (an earlier
launch's app that is still ending, another app), the game gets the next free port of `47800..47899`
instead and the log says `device port <p> is taken on <serial>; the agent uses device port <q>`. With
every port of the range taken the launch sends no agent port and opens no forward (logged); tables
that cannot be read keep the usual port.
When the app's pid is known the launch runs `adb -s <serial> forward tcp:0 tcp:<port>` and writes
`ws://127.0.0.1:<host port>` and the token into the launch's agent directory
(`<project>/.regia/launch/agent-<id>`). Through it:

- asset edits are pushed into the device game, cooked for `android` first (`book/agents/asset-push.md`);
- the remote Outliner and Inspector list the device game as source `device` (`book/agents/live-edit.md`).

`editor.launch_status` answers `transport: { host_port }` while the forward is open (else `null`).
Stop, or the app ending, removes the forward and the directory. A forward that fails is logged
("agent transport not opened") and the launch goes on without push or remote panels. The runtime
refuses a malformed extra and logs one of these codes (the launch then runs with no options):
`dev_launch_too_long`, `dev_launch_bad_version`, `dev_launch_bad_field`, `dev_launch_bad_hex`,
`dev_launch_bad_level`, `dev_launch_bad_arguments`, `dev_launch_bad_port`, `dev_launch_bad_token`,
`dev_launch_agent_incomplete`.

## Platforms (P-343)

Window → Platforms shows the selected platform's toolchain, SDK and other doctor checks.
**Re-check** starts a cancellable editor job; fixes are displayed as text and are never
executed. A failed check for the launch target shows a warning on the launch bar. Switching
projects invalidates cached results. macOS is a shipping platform (ADR-8821); its checks are the macOS toolchain checks of `regia doctor --platform macos` (`crates/regia_cli/src/commands/doctor.rs`).

`editor.platform_check` takes `op` (`status`, default; `recheck`), `platform` (for recheck:
`standalone` resolves to the host, or `linux`, `windows`, `android`, `macos`), and `open`
(show/hide the window). It requires `build` permission. The editor invokes
`regia doctor --json --platform <platform> --project <root>` with argument vectors.

The answer is `{ state, job, reports, error, open }`. `state` is `idle`, `running`, `done`
or `failed`; `reports` maps platforms to doctor schema 1 documents containing `checks`
(`section`, `name`, `status`, `code`, `detail`, `fix`). A doctor exit code of 1 still yields
a completed report with `ok: false`; a malformed document or tool failure is a failed job.
`job` is `platform_check:<n>`. Poll `editor.platform_check { op: "status" }` or
`agent.job_status { job }`; cancel with `agent.job_cancel { job }` / `editor.cancel_task
{ id: "platform_check" }`. A re-check replaces the selected platform's last result.
The worker bounds captured JSON to 8 MiB and commands to 60 seconds, and stops child
process trees on cancellation. No device deployment is performed by these checks.

## Size Report (P-344)

Window → Size Report shows actual stored byte totals by category and the largest files.
A successful editor package automatically schedules a report; packaged launches also
feed the report. Desktop directories list engine binaries, shaders, audio and asset kinds;
`.fpak` payloads use the pak manifest/type and stored entry size, with header/index bytes
accounted separately. The largest pak assets are listed separately from containing files.
The directory measurement is installed contents, **not compressed tar/AppImage size**.
For archives, the existing `apk-size` command supplies entry sizes and packaging warnings;
embedded paks remain one category (per-kind archive pak inspection is deferred).

`editor.package_size_report` takes `op` (`status`, default; `refresh`), `path` (optional
package directory, APK, AAB or ZIP for refresh; defaults to the previous input), and `open`
(show/hide the window). It returns `{ state, job, report, error, open, unused_features,
feature_telemetry, feature_review_note }`. The report includes `path`, `measurement`,
`content_bytes`, `categories`, `largest`, `largest_assets` and `warnings`. Each largest
entry has `path`, `category` and `bytes`; category totals sum exactly to `content_bytes`.
Ties sort by path.
No symlinks are followed in desktop bundles; more than 100,000 files/payloads are refused.
Refresh is an editor job (`package_size_report:<n>`), queried/cancelled through the same
job methods as platform checks. It needs `read` permission and obeys request path rules
(`path_outside_project` on an escaping path). Open/refresh are mutating panel operations,
so a read-only agent session refuses them along with the combined status method.

**Feature review (ADR-10511, the KI-ED-011 default from ADR-10177):** `feature_telemetry`
stays `unavailable`. There is no play-session record, and a missing record is not a row.
The field `unused_features` keeps that name. Each element is a review object
`{ feature, review, manifests, searched, searched_count }` for `steam`, `lua`, `quick`,
`logic` or `media` when a project `Cargo.toml` enables it and no `.rs` file names the
module. Enabling means a non-optional `regia` or `regia_dylib` dependency lists the
feature (including `[workspace.dependencies]` and `[target.*.dependencies]`), or a
`[features]` entry that is in `default` or named by a `Regia.toml` / `Ferrite.toml`
`[profiles.*.features]` list forwards `regia/<feature>` or `regia_dylib/<feature>`.
A declared feature that is not on by default and not named by a profile is not a row.
Dev-dependencies and build-dependencies are not read. A source names the module when it
contains `regia::steam` / `regia_steam`, `regia::lua` / `regia_script_lua`,
`regia::quick` / `regia_quick`, `regia::logic_bridge` / `regia::logic` / `regia_ai`, or
`regia::media` / `regia_media`, on an identifier boundary. `manifests` and `searched`
are project-relative paths (`/` separators); `searched` lists at most 64 paths and
`searched_count` is the full total. The `review` string and the Size Report heading say
"review". Symlinks are not followed. `target`, `dist`, `.git` and `build` are not walked.
If the walk stops early (more than 100,000 directory entries, more than 4,000 sources,
a file over 8 MiB, or a read error), `unused_features` is `[]` and `feature_review_note`
says why. Otherwise `feature_review_note` is null. The check never changes Cargo flags.

## New method contracts and errors

All new error names below are stable lowercase codes in `error.data.code`; jobs expose
`platform_check_failed` / `package_size_failed` with the failure detail. Standard dispatcher
permission/type errors still apply before handlers. Profile writes are atomic, invalid
requests do not replace the file, and status calls do not start a process. Launch profile
execution retains the existing launch stop/process-tree contract.

| Code | Meaning |
|---|---|
| `launch_profiles_no_project` | No project is open. |
| `launch_profiles_invalid` | Bad profile fields, malformed RON, unsupported version or invalid parameter type. |
| `launch_profiles_io` | Atomic save/delete failed. |
| `launch_profiles_bad_op` | `op` is not list/save/delete. |
| `launch_profile_not_found` | No recipe has the exact requested name. |
| `launch_profile_invalid` | Profile execution could not resolve its build/start-level settings, or overrides conflict. |
| `launch_profile_unsupported` | A package-off Android profile whose build profile is not dev (ADR-11360), or any package-off iOS profile. |
| `platform_no_project` | Re-check needs an open project. |
| `platform_bad_target` | Unknown platform. |
| `platform_bad_op` | `op` is not status/recheck. |
| `platform_bad_params` | Wrong parameter type. |
| `platform_busy` | A check is already running. |
| `platform_check_failed` | Worker/tool failure, timeout, malformed or unsupported doctor output. |
| `package_size_no_project` | Refresh needs an open project. |
| `package_size_no_package` | No previous input and no path was supplied. |
| `package_size_busy` | A report is already running. |
| `package_size_bad_params` | Invalid operation or parameter type. |
| `package_size_failed` | Cannot read/count the package, unsupported input, symlink, limit or tool failure. |
| `path_outside_project` | Request path leaves the allowed project/output roots. |

`tests/build_launch_tools.rs` drives all three routes through the dispatcher.
`tests/editor_launch.rs` records fake child arguments and proves package/build selection,
argument boundaries, retained source levels and early Android refusals. Unit tests in each
panel press Tab and Enter at normal and enlarged scale without a window or golden.

## iOS Simulator and iOS device (spec 140 § 5.4, ADR-10926)

On a Mac with Xcode the launch bar also offers **iOS Simulator** and **iOS device** (on other hosts
they are disabled, and `editor.launch` answers `ios_needs_macos`). **Refresh devices** lists the
Simulators or the paired devices by model and UDID; `(auto)` picks the booted iPhone Simulator, else
the first iPhone of the newest iOS runtime, or the only paired device with Developer Mode on.

The steps, all through the `regia` CLI (the same tools a terminal uses, `book/user-guide/ios.md`):

1. `regia package --project <p> --platform ios --format app --profile dev --json --sim` (or
   `--device <udid>`, the chosen device, so the profile is checked against it) builds and signs the `.app`; `artifact` of its JSON line is the bundle. A device build
   is signed with **your own** Apple team from `[platforms.ios]` (a free personal team works for
   testing); Regia Engine ships no team.
2. `regia install-ios --project <p> --no-build --app <app> --sim <udid> --dev-launch <value> --json`
   (`--device <udid>` for a device) installs and launches the app with the launch's dev launch
   options (start level, arguments, agent port and one-time token, ADR-8472) and keeps streaming the
   app's console into the Output Log until Stop. Its JSON result line (`{ ok, target, udid,
   bundle_id, pid }`) moves the launch to `running`; an `{ ok: false, error }` line fails it with
   `launch_install_failed` or `launch_start_failed`.
3. **Agent.** Simulator apps share the Mac's network stack: the app listens on a free port of the
   Mac's loopback, the launch writes that endpoint and token into its agent directory, and
   `editor.launch_status` reports `agent: ws://127.0.0.1:<port>` (connect with `Client::connect`). A
   device app gets this Mac's LAN address in the dev launch's `h` field, starts its LAN listener that
   admits only this Mac (ADR-10755), and prints `regia agent listening <addr>:<port>`; the launch
   reports that as `agent` (connect with `Client::connect_remote` and the token from the dev launch).
   When that line has not arrived 5 s after the app started, the editor also browses Bonjour for the
   app's bundle id and takes the address only if exactly one private IPv4 address answers on the
   launch's own port ([Bonjour](kib-ios-lifecycle-platform.md#bonjour)).
   The first device launch shows iOS's Local Network prompt on the device: tap Allow.

**Stop** kills `regia install-ios` with its tree and then ends the app: `xcrun simctl terminate <udid>
<bundle id>` on the Simulator, `xcrun devicectl device process terminate --device <udid> --pid <pid>`
on a device.

**Saved profiles.** A [named launch profile](#named-launch-profiles-p-342-adr-7843) with `target`
`ios-simulator` or `ios-device` drives the same steps: `build_profile` goes to `regia package
--profile`, `device` is the UDID, `cook: "full"` runs a full `ios` cook before the package step (the
package step cooks what changed in every case), and `start_level` and `extra_arguments` travel in the
dev launch. `package: false` answers `launch_profile_unsupported`: iOS has no installed-app reuse. A
`shipping` profile ignores the dev launch options, so it has no agent and takes no asset pushes.

```json
{"method":"editor.launch_profiles","params":{"op":"save","profile":{
  "name":"iPhone review","target":"ios-device","build_profile":"dev","cook":"incremental",
  "package":true,"device":null,"start_level":"levels/review.level.ron","extra_arguments":[]
}}}
```

**Asset push and fast iterate.** While a dev launch runs, live-cooker rebuilds and
`editor.fast_iterate_push` reach the app ([asset push](asset-push.md), [fast iterate](fast-iterate.md)).
Both cook the project for `ios` first. On the Simulator they connect over the Mac's loopback. For a
device the launch writes the address from the app's console line and the launch token to
`lan_endpoint.json` in its agent directory, `<project>/.regia/launch/agent-<id>` (readable by the owner
only, removed when the launch ends), and the editor connects with `Client::connect_remote`, which
accepts private LAN addresses only. `endpoint.json` keeps meaning a loopback endpoint. Until the app
prints that line, `editor.fast_iterate_push` answers `fast_iterate_no_transport`. The app stores pushed
files in its sandbox's cache folder, never in its signed bundle.

Not yet on iOS (known gaps): the remote Outliner and Inspector (they follow standalone and Android
launches only) and the device screen mirror (Android only).

`cargo test -p regia_editor --lib kib_ios_package_metadata` covers this with fake `regia` and `xcrun`
programs on Linux and macOS: profile round trip and refusals, the arguments a profile launch passes,
and both push paths. It needs no Mac, device or signing identity, so it does not prove the behavior of
Apple's tools.

### Android dev APK reuse (ADR-11360)

A saved Android profile with `build_profile: "dev"` and `package: false` now skips packaging and
installation. It cooks the Android cache according to the profile, creates a launch-owned
loopback cache host and an adb reverse mapping, and passes an explicit remote-assets capability
in the dev-launch intent. Prepare the installed `--no-content` APK as described in
[Fast iterate](fast-iterate.md#host-served-cooked-assets-adr-11360-p-300p-342). Other Android
package-off build profiles still answer `launch_profile_unsupported`. The transient intent's
new error `dev_launch_remote_incomplete` means a remote port and token did not come together.

Native process cancellation acceptance (P-342): `cargo test -p regia_editor --test parity16_process_cancel` runs on Linux, Windows, and macOS. It drives the dispatcher, waits for real child/grandchild readiness, calls `editor.launch_stop`, then tests both `editor.cancel_task` and `editor.cancel_job` against package jobs. Closed lifetime sockets prove both processes ended; private staging is removed without publishing unfinished output. No GPU or Android device is needed. A cross-compiled executable must still run on Windows to establish the Windows result.

`cargo test -p regia_editor --test headless_editor parity16_launch_profiles_agent_smoke` exercises saved dev Android Package-off profiles through a real editor process, `play.wait_until`, `play.expect`, and an offscreen viewport screenshot. Run with an adapter (lavapipe works). This smoke does not launch an Android app or prove the windowed Launch Profiles layout.

The portable acceptance also simulates endpoint publication failure: an allocated forward must be removed before Stop, with no advertised agent/transport or device remote source. It uses only self-executable adb replies and private temporary files; it does not contact a device.

## Code reload into the launched game (`editor.launch_reload_code`, P-301, ADR-12506)

A launched game is its own process with the game linked in statically, so the in-editor dylib
swap ([hot reload](hot-reload.md)) cannot reach it. Its code reload is a relaunch that carries the
game's state through the save system (spec 20 § 7). The same request runs from the launch bar's
**Reload code** button, the palette command `launch.reload_code` (Launch category, Ctrl+Alt+R)
and this method.

Mutating, permission `build`. No params. Returns the `editor.launch_status` object plus
`queued: true`. The request only queues the reload; the launch worker runs it while the game keeps
running, in this order:

1. Rebuild: standalone, the launch's own `cargo build` of the launcher; Android, the launch's
   `regia package --platform android` of the dev APK. A failed build leaves the old game running
   and sets `code_reload.error`.
2. Save: `save.save { slot: "code-reload" }` over the launch's agent transport (on Android the
   forwarded endpoint). A game without `SavePlugin` or without the agent feature carries nothing:
   `code_reload.carried` is `false` and the restore is skipped; the reload goes on.
3. Stop the old game: standalone, its process tree; Android, logcat, `am force-stop`, the old
   forward, then `adb install -r` of the new APK (the app's data, and the slot, survive `-r`; a
   failed install fails the launch).
4. Start the new build with the same environment (Android: the same intent options and agent token,
   a new device port and forward).
5. Restore: wait up to 60 s for the new game's agent endpoint, `save.load` the slot, `save.delete`
   it. The game's `SavePlugin` then writes `regia_framework::save_game::CodeReloaded { slot }`: game
   code that restarts threads or rebuilds caches after a reload reads that message.

On Windows cargo cannot replace a running `.exe`, so the save and the stop run before the build;
a failed build starts the previous binary again and restores the slot into it.

`editor.launch_status` gains `code_reload: { phase, reloads, failed, carried, ms, error, diagnostics, log_tail }`:

Before any launch starts, `code_reload` is `null`.

- `phase`: `idle`, `queued`, `building`, `saving`, `restarting` or `restoring`.
- `reloads` / `failed`: reloads finished and reloads that ended with an error, for this launch.
- `carried`: `true` when the state was saved and restored, `false` when nothing was carried,
  `null` before the first reload or when no state-carry outcome completed (including a fatal
  reinstall or restart failure).
- `ms`: the last reload's wall time, from the worker starting the rebuild to the end of the restore.
- `error`: the last reload's error message, else `null`.
- `diagnostics`: bounded array (cap 32) of `{ level, code, message, file, line, column }` parsed
  from cargo `--message-format=json-render-diagnostics` compiler messages (or fallback stderr lines
  for packaging tools). Compiler errors and reload failure summaries are also logged at `ERROR`
  level to `regia_editor::launch` with `file:line:col` paths so Output Log links open the failing
  line in the IDE.
- `log_tail`: last lines of the failed reload step's output (empty after a clean reload).

A failed restore increments `failed` and sets `error` while the new game keeps running. The saved
slot is retained when `save.load` fails, so it can be inspected or loaded again.
Fatal reinstall or restart errors also update the reload's failure count and error message.

The agent alias `editor.command { "run": "launch.reload_code" }` requires both `edit_scene` and
`build`. It forwards through the reload method's dispatcher, preserving the caller's scope, rate
limits and audit. Launch refusals use the same JSON-RPC errors as the direct method; a denied
permission answers `F0012`, and a tool scope that cannot call the method answers `tool_scope_denied`.

The launch stays `running` through a reload; Stop during a reload stops the launch as at any other
time.

| Code | When |
|---|---|
| `launch_reload_not_running` | No launched game is running (none started, it exited, it failed, or Stop was asked). |
| `launch_reload_busy` | A code reload of this launch is already queued or running (`code_reload.phase`). |
| `launch_reload_unsupported` | An iOS launch, or an Android launch with `package: false` (no APK to rebuild). |
| `launch_device_claimed` | The target device is currently claimed by another user (`editor.device_claim`); the message names the holder. |

Tests: `cargo test -p regia_editor --test editor_launch code_reload` drives the method through the
dispatcher against fake cargo, `regia` and adb tools and a fake game agent (standalone save, stop,
restart and restore; a failed build that keeps the old game; a game without an agent; the Windows
order with a failed build; the Android repackage, reinstall and restart).

`cargo test -p regia_editor --test headless_editor parity17_launch_code_reload_agent_smoke`
checks the real editor process: direct/palette refusal parity, unchanged idle status, `play.wait_until`,
`play.expect`, a screenshot and clean shutdown. It requires an adapter; lavapipe is sufficient.
`cargo test -p regia_framework --lib a_code_reload_slot_load_raises_code_reloaded_once` covers the
hook.

Packaged Android games store pushed cooked assets and UI source overrides in app-private storage,
including dev launches that use the packaged content instead of remote asset streaming.

Saveable state uses collision-safe component identifiers (ADR-13106), including when the platform
and scene both register a type named `Name`. See [colliding component names](save-entity-refs.md#colliding-component-names).

### IDE code watch (`editor.launch_code_watch`, COD-01, ADR-14453)

Mutating, permission `build`. Reads or configures automatic launched-game code reloading when Rust
sources (`*.rs`, `Cargo.toml`) are saved in an external IDE or when an IDE build task creates
`<project>/.regia/launch/reload-trigger` (spec 20 § 7.1).

| Param | Type | Required | What it does |
|---|---|---|---|
| `enabled` | boolean | no | Enable or disable automatic code reload on IDE saves and triggers. |
| `debounce_ms` | integer | no | Quiet period in milliseconds (`0..=30000`, default `500`) after the last source save before queuing a reload. |
| `watch_trigger` | boolean | no | Enable or disable polling `<project>/.regia/launch/reload-trigger` (default `true`). |
| `check_now` | boolean | no | `true` pumps pending source and trigger events immediately before returning. |

Returns `{ enabled, watching, debounce_ms, watch_trigger, trigger_path, pending_changes, reload_owed, triggered_reloads, last_changed, watch_error, diagnostics }`:

- `watching`: `true` when an OS file watcher is attached to the running launch's project root.
- `reload_owed`: `true` when an edit or trigger arrived while `code_reload.phase != idle`; one
  follow-up reload queues automatically as soon as `phase` returns to `idle`.
- `last_changed`: the last saved source path relative to the project root, `"reload-trigger"`, or
  `"(watch rescan)"` when the OS reported lost file events (a save may have been missed, so a
  reload is queued). Files under `target/`, `.git/`, `.regia/`, `assets/` and `build/` at any depth
  never count, so a rebuild's own output does not queue another reload.
- `watch_error`: why the OS watcher could not start, or why trigger polling stopped: a
  `reload-trigger` that cannot be removed queues one reload, then `watch_trigger` turns `false`
  so it does not queue one every frame.
- `diagnostics`: the current launch's latest `code_reload.diagnostics`.

| Code | When |
|---|---|
| `launch_watch_bad_debounce` | `debounce_ms` exceeded `30000`. |
| `launch_watch_bad_params` | A parameter had the wrong JSON type. |

#### Launch bar UI, preferences, palette command and notifications (ADR-14892)

- **Launch bar toggle:** **Auto-reload code** (`LAUNCH_AUTO_RELOAD_CODE`, backed by `editor.launch_code_watch`) sits beside **Reload code** in the Output Log launch bar. It is reachable by Tab + Space, carries its accessible label, respects theme tokens and `ui_scale`, and syncs `launch.auto_reload_code` in `EditorPreferences` (off the undo stack).
- **Diagnostic error badge:** When a code reload finishes with an error (`code_reload.phase == idle` and `code_reload.error != null`), the launch bar renders a theme-colored **Code reload failed** badge (with the compiler error count when parsed diagnostics are present) and shows the first diagnostic in its hover tooltip. When that diagnostic has `file:line`, the badge is a keyboard-reachable button (`LAUNCH_OPEN_RELOAD_ERROR`, backed by `editor.log_open_link`) that opens the failing line in the configured code editor. Watcher startup or trigger-removal errors show an accessible warning glyph.
- **Command palette:** `launch.toggle_auto_reload_code` (category `Launch`) toggles automatic launched-game code reloading. When invoked by an agent via `editor.command { "run": "launch.toggle_auto_reload_code" }`, it forwards through `editor.launch_code_watch`, preserving `Permission::Build`, `ToolScope`, rate limits, and audit.
- **Editor preferences:** `launch.auto_reload_code` (bool, default `false`, Basic tier) and `launch.code_reload_debounce_ms` (integer `0..=30000`, default `500`, Advanced tier) live under the **Code** category in `editor_prefs.ron` and apply live into `LaunchCodeWatch` without touching the undo stack.
- **Notifications:** Each completed or failed launched-game code reload posts once to the Notification Center (`editor.notifications`, `source: "launch"`): `info` with reload timing on success, or `error` with the first diagnostic (or error text) on failure.

Tests: `cargo test -p regia_editor --test launch_code_watch` covers path filtering, cargo JSON
diagnostic parsing and clickable Output Log links, debounced IDE saves, error-level failure
logging, mid-reload `reload_owed` coalescing, `.regia/launch/reload-trigger`,
`editor.launch_code_watch` refusals, notification posting per outcome, and clicking the launch bar
diagnostic badge. `cargo test -p regia_editor --test launch_code_watch_ui` covers cross-platform
preference sync and persistence, keyboard reachability and AccessKit audit of the launch bar toggle
under `ui_scale`, and command palette `Permission::Build` / `ToolScope` parity.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.device_mirror
editor.launch_devices {"target": "android"}
editor.launch_status
editor.launch_stop
editor.package_size_report
editor.platform_check
editor.launch_reload_code
editor.launch_code_watch {"enabled": true, "debounce_ms": 500}
```
