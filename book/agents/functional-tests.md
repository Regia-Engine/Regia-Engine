# Functional tests: place a test in a level, run it, read the verdict

A **functional test** is an entity with a `FunctionalTest` component placed in a level. Playing the level can run it; `regia test` runs
every test of a level and exits with a code CI understands, so a team tests gameplay with the level data the game ships, without an
outside script holding the connection. `regia test` sets `REGIA_SESSION_RENDER=0`. A game that starts through `regia::run_with` then runs with no window, no surface and no GPU device; the simulation and the agent server still run. Unset, the same game opens its window (spec 41 § 2.8). Everything is counted in fixed-step frames: no limit, wait or order depends on a clock.

Without `regia_framework::functional::FunctionalTestPlugin` (dev and test builds only) every `functest.*` method answers `F0002` with
`data.reason: "no_runner"`. Formats: `FunctionalTest` (`docs/formats/functional-test.md`), `.functest.ron` (`docs/formats/functest-ron.md`),
`<level>.expected.ron` (`docs/formats/expected-ron.md`), `TestReport` (`docs/formats/test-report.md`),
`config/test_presets.ron` (`docs/formats/test-presets-ron.md`).

## Lifecycle

| Step | When | Rules |
|---|---|---|
| Setup | once, when the run opens | settings overrides apply first |
| Ready gate | each frame until `ready` returns true | past `ready_limit` the run ends `Aborted` with `ready_timeout` and the body never begins |
| Begin | once per pass | ticks begin next frame |
| Tick | each frame while active | the body may conclude at any time |
| Conclude | once per pass | a verdict and a message; a second conclude in the same pass is ignored |
| Next pass | if passes are queued | labels run in sorted order; at most 32 passes (`too_many_passes`) |
| Teardown | once after the last pass, always | body hook, scoped entities, restored settings, restored viewpoint |

Verdicts: `Pending`, `Active`, `Passed`, `Failed`, `Aborted` (could not run to a decision: ready timeout, panic, bad setting or body, too many
passes), `Undecided` (the pass ended without a verdict). A run's verdict is its worst pass. Assertions never panic: they record a failure
(deterministic text, with the step name in brackets) and the pass ends `Failed` even if the body concluded `Passed`. A panicking body ends `Aborted`
with `panic: <text>` and still tears down.

## The recipe

```json
functest.create { "name": "doomed", "body": "script:tests/doomed.functest.ron", "tags": ["demo"],
                  "script": "(format_version: 1, steps: [(name: \"never\", wait_until: Some((condition: (resource: \"Score\", path: \"n\", op: \"gte\", value: 999), within_frames: 30)))])" }
→ { "entity": 4294967301 }
functest.run { "tags": ["demo"] }         → { "started": 1 }
play.wait_until { "condition": ... }       // or poll functest.status until "finished": true
functest.status {}                         → { "state": "done", "done": 1, "total": 1, "finished": true }
functest.results {}                        → { "tests": [ { "name": "doomed", "verdict": "Failed",
                                                "message": "step `never` failed; [never] wait_until not satisfied within 30 frames: ...",
                                                "steps": [ { "name": "never", "verdict": "Failed" } ] } ], "exit_code": 1 }
```

Make the test fail on purpose and confirm `Failed` with the step name and the failure text before trusting a green run.

## Methods

| Method | Class | Params | Result |
|---|---|---|---|
| `functest.list` | read | `{ filter?, tags? }` | `{ tests: [{ name, level, entity, tags, enabled, description, body }] }` |
| `functest.run` | play | `{ filter?, tags?, seed?, params?, update_expected?, looped?, isolated?, level? }` | `{ started }` |
| `functest.status` | read | `{}` | `{ state, test?, pass?, frame?, done, total, finished }` |
| `functest.results` | read | `{ since? }` | the `TestReport` so far plus `exit_code`. The test that is running is not in the report until it closes. While the run is in progress and no finished test has a verdict (the report is empty, or holds only skipped tests), `exit_code` is 3 even though `functest.status` has `state: "running"` and `finished: false`. 3 means no verdicts yet, the same code as a selection that ran nothing. |
| `functest.abort` | play | `{ reason? }` | `{ aborted }` |
| `functest.create` | edit scene | `{ name, body, script?, tags?, frame_limit?, at? }` | `{ entity }` |
| `functest.bless` | edit scene | `{ test, key?, confirm }` | `{ written }` |

`filter` is a name glob (`*`, `?`) or an array (any-of); `tags` must all be present. Disabled tests are listed and skipped; a skipped test is not a pass.
`isolated: true` reloads the level before every test, the same hook as the `isolated` tag, and a test that also carries the tag reloads once. It needs the runner's reload hook.
`level` is a project-relative path (`levels/a.level.ron`); `regia test --level` sends that path. An empty `level` runs the tests already in the world. A `.expected.ron` this build cannot read aborts the run and is not rewritten.
`functest.bless` writes the values a test observed in the last run into its `.expected.ron`; without `confirm: true` (given after the owner reviewed the
diff) it answers `needs_confirmation`.

## Errors

`F0002` with `data.reason`: `no_runner` (plugin absent), `no_tests` (nothing enabled matches), `already_running`, `not_running`, `test_not_found`,
`script_invalid` (the `.functest.ron` does not parse), `needs_confirmation`, `bad_params`, and `not_playing` (reserved for editor hosts whose world is not
in play mode; the in-game agent never raises it). `body_not_found`, `setting_unknown`, `ready_timeout` and `too_many_passes` end a run `Aborted` and appear
as the test's `message` in `functest.results` (the message starts with the reason).

## Writing the body

**Script** (`.functest.ron`): steps with `do` (input injection), `wait_until` (the `play.wait_until` condition and a `within_frames` count) and `expect`
(`play.expect` conditions evaluated in one frame). A failed expectation, or a `do` action the input service refuses, fails the pass at
the end of its step with "step `<name>` failed". See the format page.

**Rust**: implement `regia_framework::functional::TestBody` (`setup`, `ready`, `begin`, `tick`, `conclude`, `teardown`, `wants_pass_now`, `summary`),
register it with `app.register_functional_test::<MyTest>()`, and select it with `body: Rust("my_game::MyTest")`. Through `TestContext`: assertions
(tolerance equality for floats, vectors, quaternions, transforms and matrices; facing equality; exact; the six relations; entity checks;
`condition`), `begin_step`/`end_step`, `spawn_scoped`, `override_setting`, `add_pass`, `param`, a seeded `rng`, and `expect_value` against the
level's expected-value file.

## The command line

```
regia test [PROJECT] --level L [--filter G]... [--tag T]... [--seed N] [--param k=v]... [--report FILE] [--junit FILE] [--update-expected] [--loop] [--isolated] [--exe PATH]
regia test [PROJECT] --level L --preset NAME [--report FILE] [--junit FILE] [--seed N] [--param k=v]... [--update-expected] [--isolated] [--exe PATH]
regia test [PROJECT] --platform android [--address attached|127.0.0.1:PORT] [--filter G]... [--tag T]... [--seed N] [--param k=v]... [--report FILE] [--junit FILE] [--preset NAME] [--isolated]
regia test session FILE [--recover] [--keep-artifacts] [--param k=v]... [--exe PATH]
regia test fleet --copies N [--level L] [--driver D] [--detect KINDS] [--frames F] [--json FILE] [--exe PATH] [--arg ARG]...
```

Exit codes of `regia test` and `regia test session`: **0** all passed, **1** at least one `Failed`, **2** at least one `Aborted` or `Undecided` (or a session aborted),
**3** no tests ran (an empty run is not a pass), **4** harness or launch failure. `regia test` starts the project's game on the level
(`REGIA_START_LEVEL`) with `REGIA_SESSION_RENDER=0`. A game that starts through `regia::run_with` then opens no window (spec 41 § 2.8). The command runs the tests through `functest.*` and writes the JSON report and JUnit XML.

`--preset NAME` runs a saved preset from the project's `config/test_presets.ron`, or a built-in (`All`, `Failed last run`, `Smoke`), instead of `--filter`, `--tag` and `--loop` (those three conflict with it). The tests the preset names that the level has run in the level's order; the ones it names that the level lacks are listed and not run. The preset's repeat count, stop-on-failure and reload setting are used. `Failed last run` reads the previous `--report` file and exits 3 when that report has no failure. `--isolated` reloads the level before every test; a preset with `isolated_reload` sends the same request.

`--platform android` (ADR-2137) starts nothing: it runs the tests of the game already running on the attached device, through the
endpoint `regia install-android --attach` wrote (`--address attached`, the default) or a port you forwarded (`127.0.0.1:<port>`), with
the same report files and exit codes. The device runs the level it was started with, so `--level`, `--exe` and `--loop` are refused there.
Without the agent files the command says to run `regia install-android --attach` first and exits 4.

```sh
regia install-android --attach            # forward the agent port, write .regia/agent/endpoint.json and token
regia test --platform android --filter "smoke*" --junit device.xml
```

## Sessions

`<name>.session.ron` (format `Session`, v2; v1 files read unchanged) names the roles of a playthrough: `build` (`Cargo`, `Packaged` or `Remote`),
`roles` (name, kind `Server`/`Client`/`Game`, count, args, driver, render, env, and since v2 `remote`), the `tests` each role runs, optional harness `script` calls, `limit_frames`,
`max_restarts` (default 2), `allow_errors` and `keep`. The harness starts roles in listed order, each with its own agent directory
(`REGIA_AGENT_DIR=<artifacts>/<session>/<role>-<n>/agent`), waits for the agent, runs the tests, then stops each process (stdin closes; a process that
ignores that is killed). In role arguments `{server}` is the first server's address, `{port}` the instance's own OS-assigned port and `{param:key}` a
`--param`.

The session **passes** only if every process exited 0 (or was stopped by the harness at the end), every reported test is `Passed`, no log `ERROR` line outside
`allow_errors` appears, no panic/assert/fatal marker appears (`panicked at`, `assertion failed`, `FATAL`, `fatal runtime error`) and no crash bundle
(a `crash/` folder with files, or a `.dmp`) was written. Artifacts are `<artifacts>/<session>/<role>-<n>/` (stdout and stderr logs, the agent folder) and either
`session-result.json` (clean run only) or `session-failure.json`. With `--recover` the harness writes `session-progress.json`, restarts a role whose process
died and skips tests recorded as complete; after `max_restarts` the session ends `Aborted` with `too_many_restarts`.

`limit_frames` reaches every role as `REGIA_SESSION_LIMIT_FRAMES` (only when above 0; a role's own `env` entry wins); the harness itself does not enforce it.

**`keep.screenshots_on_failure`** (ADR-2755). When true, each failed step of a rendering role (`render: true`) saves a screenshot through `seeing.screenshot` while the process still runs: a test whose verdict is not `Passed` (`test:<name>`) or a failed `script` call (`script:<method>`). The PNG is `<artifacts>/<session>/<role>-<n>/failure-<k>.png` next to the logs, and the outcome (`session-failure.json`, the `processes[].screenshots` list) names it: `{ step, file, reason }`. A role that does not render, no display, or a failed screenshot call saves nothing and records the `reason`; it never fails the run by itself (the session's `reasons` stay the test's own). `false` (the default) asks for no screenshot. A passing session takes none.

**The arena smoke session** (spec 41 test 19, ADR-2755): `samples/arena/smoke.session.ron` starts `arena --smoke --bots 3 --seed 7` (the binary installs the functional-test runner and one placed test, `arena_smoke`, tagged `smoke`: the match is in warm-up or the round, its clock advances and pawns exist after 90 frames). `render` is unset, so the harness sets `REGIA_SESSION_RENDER=0`. The arena binary calls `regia::run_with`, so that value runs it with no window. The in-process test `samples/arena/tests/smoke_test.rs` uses `MinimalPlugins` and opens none:

```sh
regia test session samples/arena/smoke.session.ron        # Linux (lavapipe or no GPU) and Windows alike
```

The device half is spec 41 test 20 (`regia test --platform android`, above).

A game picks up its driver from `REGIA_SESSION_DRIVER` (`regia_framework::functional::SessionDriverPlugin`; hooks `on_launch`, `before_level_load`,
`after_level_load`, `on_step`, `finish(code)`).

### A server and its clients

A networked game runs the same way (spec 41 test 21, ADR-16840). List the server first: the harness waits for its agent, runs its script
calls and its tests, and only then those of the clients. All roles are started before the first script call. This session waits until both clients have joined, lets the server's own test change a replicated
component, and then checks the value on each client:

```ron
(
    format_version: 2,
    build: Cargo(package: "my_game"),
    roles: [
        (name: "server", kind: Server, args: ["--listen", "127.0.0.1:{port}"], tests: ["raise_counter"]),
        (name: "client", kind: Client, count: 2, args: ["--connect", "{server}"], tests: ["counter_arrived"]),
    ],
    script: [
        (role: "server", call: "play.wait_until", params: Some({
            "timeout_ms": 90000,
            "condition": {"entity": {"name": "net-probe"}, "component": "NetProbe", "path": "peers", "op": "eq", "value": 2},
        })),
        (role: "client", call: "play.wait_until", params: Some({
            "timeout_ms": 90000,
            "condition": {"entity": {"component": "NetCounter"}, "component": "NetCounter", "path": "value", "op": "eq", "value": 41},
        })),
    ],
)
```

`--listen` and `--connect` stand for your game's own arguments, and `NetProbe` and `NetCounter` for its own components: the harness only fills in
`{port}` and `{server}`. A call to `client` goes to every client instance. Keep these rules in mind:

- **Ports.** Never write a fixed port. `{port}` was free for both UDP and TCP on 127.0.0.1 when the harness picked it, and no two instances of a session get the same one.
- **Listen before you are ready.** Open the server's socket before the agent plugin publishes its endpoint, so a ready server is a listening one.
- **Conditions.** A `play.wait_until` that runs out of time and a `play.expect` with a failed assertion fail the session, and the reason names the time-out or the assertion. Wait for a condition; do not sleep.
- **A dead role.** A process that exits is reported as `client-1 exited with Some(3)` followed by the last lines of its log. One that never publishes an endpoint is reported with the time waited.
- **Poor networks.** Set the link's conditioner in the game (`LinkOptions::conditioner`, for example `ConditionerConfig::from_profile("wan_stress")`) and run the same session.

The working program is `crates/regia_cli/tests/session_harness/net_child.rs`, and its sessions are in `crates/regia_cli/tests/session_harness.rs`.

## The viewpoint

A test's `viewpoint` is the guid of an entity. At the first Begin the local camera takes that entity's world pose; teardown
puts it back however the run ended. The local camera is the window camera with the lowest `order`, else the lowest-order
camera of any target. A camera driven by a rig or a driver stays at the viewpoint during the run; another camera stays where
the test moves it. A guid nothing resolves, a world without a camera or a target without a transform ends the test `Aborted`
with `bad_params`, and the body never begins. A project may replace the service with `TestHooks::viewpoint`.

## Shipping builds

`FunctionalTestPlugin`, `functest.*` and `regia test` exist with the cargo feature `functional-tests` of `regia`. It is on by
default and with `agent`, so a named shipping profile with `no_default_features` leaves it out, and `ship_check` refuses a
game that turns it on there unless the profile says `allow_agent`. A body's panic cannot be caught under `panic = "abort"`.

`regia package --profile shipping` leaves the `FunctionalTest` entities and their descendants out of every level, with a
warning count, and the `.functest.ron`, `.expected.ron` and `.session.ron` files out of the package. Other profiles keep them.

## The Tests panel

The editor's Tests panel lists the open level's tests with tags, owner and last verdict, ticks a selection, runs it in
play-in-editor (starting play when stopped) and shows the report with its step names. A click selects the placed entity.
Placed tests draw a box with the name and a line to the viewpoint. The `functest.*` methods stay the primary surface; these
read and drive the panel a human sees:

| Method | Class | Params | Result |
|---|---|---|---|
| `editor.tests_panel_state` | read | none | `{ tests: [{ name, tags, owner, description, enabled, entity, verdict, chosen }], running, queued, status, report }` |
| `editor.tests_panel_run` | play, mutating | `tests?` | the state, plus `started` |
| `editor.tests_panel_open` | edit_scene, mutating | `test` | `{ entity }` |
| `editor.tests_panel_view` | read | `filter?, status?, group?, collapse?, expand?, clear_selection?, select?, select_visible?` | `{ filter, status, group, visible: [{ name, path, status, warnings, errors, duration_ms, chosen }], groups: [{ key, label, depth, tests, check, collapsed }], selected }` |
| `editor.tests_panel_preset` | read | `action, name?, overwrite?` | `{ presets, builtin, saved, missing, run_settings, view }` |
| `editor.tests_panel_stop` | play, mutating | none | the state |
| `editor.tests_panel_export_csv` | read | `path?, format?` | `{ text, rows, path }` |
| `editor.tests_panel_screenshot_review` | play, mutating | `test, image, backend?, preset?, channel?, local?, global?, luminance_only?, allow_shift?` | `{ test, backend, verdict, reference, comparison, candidate, diff }` |
| `editor.tests_panel_screenshot_accept` | review, mutating | `test, backend?` | `{ reference }` |

`no_tests` when nothing enabled is selected, `already_running` during a run, `test_not_found` for an unknown name, and a
`status` starting `no_runner` when the play session has none. A run ends with the play session: the status says so.

The state's tests also carry `path` and `status`, and the state adds `progress { done, total, test, step, elapsed_ms,
estimate_ms, repetition, stopping }`, `missing` (tests a preset named that the level lacks) and `reviews` (the
screenshot reviews of this session, each like the `editor.tests_panel_screenshot_review` result).

### Paths, filters and groups

Each test has a dotted path `source.level.name`: `placed` for tests placed in a level, then the level file's stem
(`unsaved` for a level never saved), then the test name. The filter matches words case-insensitively against the path,
`tag:name` matches a tag, and a leading `-` excludes what the term matches; every term must hold. The status toggles
`passed`, `failed`, `errored`, `skipped`, `not_run` and `has_warnings` hide or show rows (`errored` is an aborted test,
`skipped` a disabled or skipped one; with `has_warnings` on only tests with notes show). Filtering never changes the
selection; `select_visible` selects exactly the rows shown and nothing else.

`group` arranges the tree by `path` (one level per dotted segment), `tag` (a test with two tags sits under both;
`untagged` collects the rest), `level` or `result`. Each group row has a check of `all`, `none` or `some` for its
tests; ticking a group ticks all its tests. `collapse` and `expand` take a group's `key`. All of this is view state:
none of it is on the undo stack.

### Presets

A preset holds the selection, the filter, the toggles, the grouping and the run settings (repeat count, stop on the
first failure, isolated reload). `All`, `Failed last run` and `Smoke` (tests tagged `smoke`) are built in and cannot
be saved over or deleted. Saving over a saved preset answers `preset_exists` unless `overwrite: true`; the panel asks
before replacing. Applying a preset that names tests the level lacks selects the rest and answers their names in
`missing`. With a project open, saved presets are `config/test_presets.ron` (format `test-presets` v1,
`docs/formats/test-presets-ron.md`, ADR-15233). The file is read again before every preset action, so a preset stored
by another editor is kept, and a fresh editor on the same project lists them after a restart. `test_presets_unreadable`
names a file that does not parse (it is not overwritten). `test_presets_io` names a write that failed. `regia test --preset`
runs the same file.

### Stop, repeat and progress

`editor.tests_panel_stop` lets the running test finish, teardown included, then ends the run: the tests after it stay
`not_run` and no further repetition starts. The repeat count (1 to 100) reruns the selection; the report shown is the
last repetition's. Stop on first failure ends the run, and any repetitions, after the first failed or aborted test.
The progress bar shows done of total, the elapsed time and an estimate from the mean test time so far, and the current
test and step.

### Export

`editor.tests_panel_export_csv` writes the rows the view shows, in view order, with the columns `path, verdict,
duration_ms, warnings, errors, message` (warnings are the test's notes; errors its failed or aborted passes and steps).
Without `path` the text comes back in `text`; with one, the file is written atomically under the project.
`format: "tsv"` answers the selected shown rows tab-separated, the same text the panel's Copy button puts on the
clipboard. `no_run` before any run, `nothing_visible` when the view is empty (the panel greys the button out then).

### Screenshot review

References live at `tests/screenshots/<test>/<backend>.png`. Extra accepted looks sit beside it as
`<backend>.<variant>.png`; a capture passes when it matches any of them. A backend with no reference of its own is
compared with the `lavapipe` one. `editor.tests_panel_screenshot_review` compares a captured PNG and answers
`passed`, `failed` or `needs_review` (no reference yet), copying the candidate and, on a failure, a difference
picture (differing pixels in red over a dimmed copy) to `Saved/TestRuns/screenshots/<test>/`.

Two bounds decide a comparison. A pixel differs when any channel is further apart than the channel tolerance. The
local bound caps the share of differing pixels inside every 16x16 block; the global bound caps the share over the
whole picture. An object that moved a little fails the local bound where it was and where it went, even when the
global share stays small. The presets:

| Preset | Channel | Local | Global |
|---|---|---|---|
| `exact` | 0 | 0 | 0 |
| `low` (default) | 2 | 0.02 | 0.001 |
| `medium` | 8 | 0.05 | 0.005 |
| `high` | 24 | 0.15 | 0.02 |
| `custom` | `channel` | `local` | `global` |

`luminance_only` compares the brightness of each pixel instead of its three channels, so a hue drift with equal
brightness passes. `allow_shift` lets a pixel match any of its eight neighbors in the reference, which absorbs
one-pixel rasterization jitter along edges.

`editor.tests_panel_screenshot_accept` writes the reviewed capture as the reference (atomically) and marks the review
passed; the next review of that test and backend passes. It needs the `review` grant, which only the owner gives an
agent. Errors: `bad_params` (missing names, an unknown preset, `custom` without its three numbers), `no_project`,
`bad_path` (an image outside the project or not a `.csv` export path), `image_unreadable`, `review_failed`,
`no_review` (accept before a review), `accept_failed`, `export_failed`, `not_running` (stop with no run),
`unknown_preset`, `preset_exists`, `builtin_preset`.

## Device instances

`build: Remote(address: "attached")` drives the one game already running on a device. First run
`regia install-android --attach`: it forwards a port and writes `.regia/agent/endpoint.json` and `token`. `attached` uses that
endpoint; `127.0.0.1:<port>` connects to a port you forwarded yourself, with the same token. Any other address is refused, because
the token only goes to the loopback address. The session lists one role with `count: 1`.

The harness runs the session's script calls and tests over that connection. The process appears in the outcome with `remote: true`
and `exit_code: null`. A lost connection fails the session; there is no restart.

**A device role in a local session** (format v2, ADR-2137). With a local build (`Cargo` or `Packaged`), one role may carry
`remote: Some("attached")` (or `Some("127.0.0.1:<port>")`): that role is the game on the device, the others start on this machine as
usual. Roles still start in listed order, so a desktop server comes up before the device client is reached. The device role has
`count: 1`, gets no arguments and no agent directory (it is already running), is never restarted, and appears in the outcome with
`remote: true`; script calls address it by name like any role. A session file that uses `remote` must say `format_version: 2`; a v1
harness refuses v2 files, so it can never start the device role as a local process.

```ron
Session(
    format_version: 2,
    build: Cargo(package: "my_game", profile: "dev"),
    roles: [
        (name: "server", kind: Server, args: ["--server", "--port", "{port}"]),
        (name: "phone", kind: Client, remote: Some("attached")),
    ],
    tests: (filter: ["smoke*"], tags: []),
    script: [ (role: "phone", call: "play.pause") ],
)
```

The device does not learn the desktop server's address from the harness: connect it from the game (a menu, a saved address) or with a
script call to a method of your game. With `adb reverse tcp:<port> tcp:<port>` the phone reaches a desktop port as its own loopback.

## Limits of this build

A `Remote` build or role starts, stops and restarts nothing and reads no device logs. At most one role per session is a device (the token
comes from the one attached device). Server-plus-client tests wait for `regia_net`; until then `count: 4` of a non-networked role proves launch, folders and order only.

Cargo builds must identify one distinct binary executable of the exact package. Build-script artifacts and package-name substrings in unrelated paths never qualify; multiple binary paths are refused. A reported `Aborted` or `Undecided` test makes the session status `aborted` and exits 2, including when other results failed.

A nonzero session `limit_frames` is forwarded as `REGIA_SESSION_LIMIT_FRAMES` for local roles and as the string parameter `regia_session_limit_frames` in `functest.run` for local and remote roles. This is an informational hint, not an enforced cap; an explicit role environment entry or functional-test parameter can override its copy.

With `keep.screenshots_on_failure: true`, the harness asks live roles with `render: true` for `seeing.screenshot` before stopping them and atomically writes `<artifacts>/<session>/<role>-<index>/failure.png`. Remote roles are captured without being stopped. A capture failure logs `session_screenshot_failed` and preserves the original verdict and exit code.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.tests_panel_open {"test": "<test>"}
editor.tests_panel_run
editor.tests_panel_state
editor.tests_panel_view {"filter": "door -slow", "group": "tag", "select_visible": true}
editor.tests_panel_preset {"action": "apply", "name": "Failed last run"}
editor.tests_panel_export_csv {"path": "Saved/TestRuns/tests.csv"}
editor.tests_panel_screenshot_review {"test": "<test>", "image": "Saved/capture.png", "preset": "medium"}
editor.tests_panel_screenshot_accept {"test": "<test>"}
editor.tests_panel_stop
functest.abort
functest.bless {"test": "door_opens"}
functest.list
```

## Many copies

`regia test fleet --copies N` starts N copies of one game (1 to 64; a larger set stays a `.session.ron`). Each copy is a `Game` role with `REGIA_SESSION_RENDER=0` and its own agent directory under `<artifacts>/fleet/game-N/agent`. The command prints one line per copy and a total line: verdict, finding counts for `dead_control`, `soft_lock`, `script_error` and `silent_audio`, peak RSS and CPU seconds. `--json FILE` writes the same report (format version 1) and still prints the lines. Exit 0 when every copy passed, 1 when any failed, 4 when the harness could not start a copy or a copy never became ready.

`REGIA_SESSION_RENDER=0` runs a game that starts through `regia::run`, `regia::run_with`, `regia::run_stages`, `regia::run_android` or `regia::run_android_stages` with no window, no surface and no GPU device. The simulation and the agent server still run. `run_stages` and `run_android_stages` run the first stage only; later stage requests are ignored. `REGIA_SESSION_RENDER=offscreen` also opens no window, but on desktop the game gets a GPU device, so `render.headless_draw` can draw its views and [`play.replay_budget`](replay-budget.md) can time them. Unset, empty, or any other value keeps the window. A `server`-feature build has no window either way.

`--detect KINDS` is a comma-separated list of `dead_control`, `soft_lock`, `script_error` and `silent_audio`. The harness calls `playtest.detect` and then `playtest.findings`. Ready is a successful `agent.hello`, so a game without the functional-test runner can still arm detectors. An unknown kind exits 4 before any copy starts (`detect_unknown_kind`). `--driver D` sets `REGIA_SESSION_DRIVER`. `--frames F` sets `REGIA_SESSION_LIMIT_FRAMES` and, when F is above 0, opens the `agent.hello` link even when `--detect` is empty, then watches F frames of advancement from the first hello in that watch, until the process exits, or until the poll budget ends (at least 60 seconds, or F/30 seconds). The absolute frame can already be past F, because every copy is started before the watch. `playtest.detect` and `playtest.findings` run only when kinds were requested. The budget is not a verdict. A stop at the end of the budget is not itself a failure. `--arg ARG` repeats extra arguments, so a template flag can be passed without a session file.

Nothing new runs inside a copy. Detectors and the frame limit are the calls and the environment variable that already exist.

On Linux and Android the report reads peak RSS from `VmHWM` in `/proc/<pid>/status` and CPU seconds from `utime` + `stime` in `/proc/<pid>/stat` (divided by `USER_HZ`, 100), sampled before the copy is stopped. The text line prints `peak_rss_bytes=n/a` when those files are missing. The JSON keeps 0 and `usage_sampled: false`. While a link is up and `--frames` is set, the same stat fields and `agent.hello`'s `frame` produce `max_step_cpu_seconds` (CPU time divided by the frames advanced in that sample). That field is JSON only. The agent poll sits inside the sample, so the figure is a little high. Targets without those files omit it.

Headless copy count on one host, an AMD Ryzen 9 9950X3D (16 cores, 32 threads). The command was `regia test fleet --copies N --frames 600` on `third_person`, with `REGIA_AUDIO=off`. The template starts through `regia::run_with` and inserts window settings; `REGIA_SESSION_RENDER=0` still opens no window. `max_step_cpu_seconds` is the largest sample across that run's copies. Peak RSS is `VmHWM` per copy, shown as the minimum and the maximum when more than one copy ran. The fleet process ran at nice 19 while the host's one-minute load average sat between about 42 and 61. It is a measurement, not a pass or fail bar for `regia test fleet`.

| Copies | max_step_cpu_seconds | Peak RSS per copy (bytes) | Result |
|---:|---:|---|---|
| 1 | 0.004615 | 217116672 | passed |
| 2 | 0.004615 | 212807680 – 213860352 | passed |
| 4 | 0.006 | 214581248 – 216043520 | passed |
| 8 | 0.004286 | 196288512 – 213823488 | passed |
| 16 | 0.006 | 217407488 – 220024832 | passed |
| 32 |  |  | failed to start |

At 32 copies, `game-24` did not publish an agent endpoint within the ready wait (1200 attempts, 50 ms apart). The harness stopped the copies already started and exited 4, so that row has no step sample and no RSS.

When a process starts its agent server and `endpoint.json` already names a live process in the same directory, and `REGIA_AGENT_DIR` is unset, the process logs a warning that names both pids and that variable. `agent.hello` then includes `endpoint_conflict` as `{ "pid": <other>, "started_unix_ms": <time> }`. The field is absent when there was no collision. The new process still replaces `endpoint.json`. `regia test fleet` sets `REGIA_AGENT_DIR` for each copy, so the copies do not share a directory.
