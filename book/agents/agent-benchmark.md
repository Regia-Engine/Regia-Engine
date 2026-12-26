# Agent benchmark

The benchmark measures how well a model builds and checks things through the agent protocol and
`regia mcp`, with no human help (`docs/specs/23-agent-native.md` § 8; target: at least 80% of the
tasks). The single-feature set is 25 tasks in `bench/agent_tasks/`. Two capstone tasks sit beside that
set and are scored on their own line; the 80% bar stays the 25. Each task has a prompt for the model, a
world to start in and machine-checkable success criteria, so a run is scored without a person looking at it.

Two things ship with the engine. The first is the proof that the set itself is sound: every task has
an **oracle**, a scripted reference solution, and the tool checks that the oracle passes every task
and that an empty run fails every task. The second is a recorded model run, scored against the bar
(see [Scoring a model run](#scoring-a-model-run) and [The recorded score](#the-recorded-score)).

```sh
cargo xtask agent-bench --oracle            # every task, capstones included, solved by its oracle
cargo xtask agent-bench --oracle --empty    # no oracle: every task must FAIL (the checks can fail)
cargo xtask agent-bench --oracle --task scatter-rocks-off-road --json
cargo xtask agent-bench --trend             # one row per record in bench/agent_scores/
```

Both run in one process with no window and no GPU. Each task gets a fresh headless app (the
`setup.target`: plugins plus the real agent server), and the setup, the oracle and the checks are
ordinary protocol calls over the WebSocket, the same ones `regia mcp` forwards.

## Running a model against the set

For each task:

```sh
cargo xtask agent-bench --serve scatter-rocks-off-road
# prints the prompt, the project directory and how to attach, then keeps the app running
```

1. Register the printed project with your MCP client, for example
   `claude mcp add bench -- regia mcp --project <project> --attach`. Keep the client's tool search
   on (see [The client's tool list](#the-clients-tool-list)).
2. Give the model the printed `prompt` and nothing else. The task's `call_budget` is the number of
   protocol calls it may use; count the tool calls of the session.
3. When the model says it is done, score it from another terminal:
   `cargo xtask agent-bench --check-only --attach <project> --json`. Stop the `--serve` process
   (Ctrl-C, or create the `stop` file in the project's `.regia/agent/`).

`--check-only` evaluates only the checks, against the engine the model drove. It reads the baselines and the setup's
variables (entity ids, say) that `--serve` saved at the end of the setup. It defaults to the task
`--serve` prepared; `--task <id>` repeats. The report lists each check with the reason it failed, and
a success rate. Failures that are not the model's fault (a missing tool, a vague guide page, an
error message that does not say what to do) are protocol or documentation bugs: fix those, not the
task.

`--attach` also takes a `ws://` URL with `--token-file <file>` for an engine you started yourself;
then no baselines or variables are available: `image_differs` checks fail, and so do checks that
name a setup variable.

## Scoring a model run

A score covers the whole set: every task, run once, with no human help.

1. For each task, pass the number of protocol calls the model made (its tool calls into `regia mcp`,
   resource reads included) to the check, and write one report per task into one folder:
   `cargo xtask agent-bench --check-only --attach <project> --calls <n> --out runs/<id>.json`.
   More calls than the task's `call_budget` fail the task, whatever its checks say.
2. Score the folder:

   ```sh
   cargo xtask agent-bench --score runs/ --out bench/agent_scores/<YYYY-MM-DD>-<model>.json
   ```

   It prints the table, then one line with the score, the bar (80%) and the failing tasks, and exits
   with failure below the bar. A task with no report counts as failed ("not run"); a report from an
   `--oracle` run is refused; the budget is always the task's own. A report's passing task flag
   cannot override a failed check.
3. Keep the record in `bench/agent_scores/`, named by the date and the model. The test
   `agent_benchmark_score_is_recorded` (`cargo test -p xtask agent_benchmark_score_is_recorded`)
   reads the newest record and checks that it covers exactly the shipped tasks, that every pass stayed
   in budget and ran every check, and that the totals add up; it prints the score and the failing
   tasks.

A task the model fails is not removed from the set or made easier. Read its checks and the model's
calls: a failure that comes from the protocol (a missing method, an error that does not say what to
do, a guide page that sends the model the wrong way) is a protocol or documentation bug to fix.

### The client's tool list

By default `regia mcp` lists every method as a tool, about 1,500 tools. Their schemas alone take
roughly 435,000 tokens of a model's context. A client that puts every tool schema into the context
fills it within a few calls, compacts the conversation away and stops. Run the model with the
client's own tool search on, so tool schemas load when the model looks them up, or start `regia mcp`
with `--toolsets core` ([Agent toolsets](toolsets.md)). Calls to the client's tool search are not
protocol calls and do not count against the budget; `toolsets` and `find_methods` calls do.

## The recorded score

`bench/agent_scores/2026-12-02-claude-opus-5-5.json`: Claude Opus 5.5, one run of the single-feature
set, with the client's tool search on and no other client tools. **15 of 25 (60%), below the 80% bar.**
It is a v1 record: it does not list capstones, tokens, wall time or a tool list. It stays the newest
checked-in model score.

| Failing task | Calls | Budget | Why |
|---|---|---|---|
| `ball-lands-on-floor` | 12 | 10 | over budget; checks pass |
| `close-the-gate` | 8 | 6 | over budget (five `nav.find_path` probes); checks pass |
| `crates-in-the-zone` | 13 | 10 | over budget; checks pass |
| `door-functional-test` | 33 | 10 | over budget; 13 `functest.create` tries to find the script shape; checks pass |
| `elevator-halfway` | 26 | 8 | over budget; 15 `sequence.player` and 6 `guide` calls to find the sequence shape; checks pass |
| `hero-slides-in` | 24 | 8 | over budget, same sequence shape search; the marker did not fire |
| `lamp-row` | 17 | 8 | over budget; one `duplicate`, `add_component` and `set_property` per lamp; checks pass |
| `reopen-the-route` | 12 | 6 | over budget; checks pass |
| `scatter-rocks-off-road` | 33 | 12 | over budget; one `spawn_primitive` per rock; checks pass |
| `settle-the-crates` | 13 | 12 | over budget; checks pass |

Nine of the ten failures did the work but used more calls than the task allows. What cost the calls:

- That run's script and sequence errors named a book page (`see book/agents/sequence-player.md`), which
  an MCP client cannot read: `vfs.read` takes `mount://` paths only. Those parse errors now name the
  `guide` topic `sequence_player` (MCP tool `guide`). The model guessed topics and probed the parser
  field by field.
- Where the oracle makes one batched `scene.apply_edits` call (the rocks, the lamps), the model makes
  one call per object.
- Several runs start with `hello` and the `guide` index, which the oracles do not.

A second run of the same model on the same day, with every tool schema in the context (no tool
search), scored 19 of 25 (76%): ten sessions ran out of context and stopped, and six tasks failed
(`door-functional-test`, `elevator-halfway` and `hero-slides-in` on their checks; `reopen-the-route` on
its checks and over budget; `halve-the-lamps` and `scatter-rocks-off-road` over budget). It is not the
record because the client could not finish its sessions.

## Capstone tasks

A capstone is `kind = "capstone"` with `format_version = 2`. It starts from an empty setup and asks for a
small finished level. The two shipped capstones are `collect-the-coins` and `door-and-key`. Each oracle is
one `scene.apply_edits`. The checks are `scene.query_entities` and `play.expect`. A capstone may set
`time_budget_s`. Going over that budget is listed on the task row and does not fail the task.

Capstones are not part of the 25. `--score` prints them on a second line. `meets_bar` uses the
single-feature rate, so a failing capstone does not pull a passing feature score under the bar, and a
passing capstone does not lift a failing feature score over it.

`timed-platforms` is not in the set. It needs moving platforms, a fall respawn and the playtest detectors.
`scene.check` is not a protocol method yet, so the capstones do not call it.

## Screenshot checks

A check may use expect kind `pixel_region`. The region is `{ normalized = [x, y, w, h] }` with each
component in `0..=1`, or `{ pixels = [x, y, w, h] }`. Exactly one of those. The check passes when at least
`min_fraction` of the pixels inside the rect differ from `background = [r, g, b]` by more than `tolerance`
on some channel. The value at the pointer is a base64 PNG string or an object with `png_base64`. The rect
is clamped to the image. A clamp that leaves no pixels fails.

The headless targets have no renderer, so no shipped task uses this check. The predicate is unit-tested on
a generated 8 by 8 PNG: differing pixels in the region pass, a blank frame fails, and differing pixels only
outside the region fail (`a_region_with_differing_pixels_passes_and_a_blank_frame_fails`). A live
screenshot task joins when a bench target can return a frame.

## Recorded cost

`--check-only` on one task accepts `--tokens-in`, `--tokens-out` and `--errors`. A token count of 0 is
refused, so a client that does not report tokens leaves the field absent. `--errors 0` is a real count of
zero protocol errors. An in-process oracle records `errors` as 1 when the task errored and 0 otherwise.

`wall_ms` is the play time of an in-process oracle. For a served task, `--serve` writes `started_ms` into
`bench_baselines.json` when the setup finishes, and `--check-only` stores the milliseconds from that stamp
to the check. A missing stamp leaves `wall_ms` absent.

`--tool-list` is `full`, `compact`, or `toolsets:<names>` (letters, digits, `_` and `-`, comma-separated).
`--client`, `--model` and `--host-class` are copied onto the report with the engine version. Totals for
tokens and wall time are present only when every task in the report has that count.

## Trend

```sh
cargo xtask agent-bench --trend
cargo xtask agent-bench --trend --json
cargo xtask agent-bench --trend --scores bench/agent_scores
```

One row per `*.json` in the score directory, oldest date first (the `YYYY-MM-DD` prefix of the file name,
then the name). Columns: date, Regia version, model, tool list, single-feature pass rate, capstone pass
rate, median calls per task, total wall time. A v1 record uses its stored success rate as the feature
rate, takes the model from the file name, and leaves the other new columns empty.

A row ends with `DROP` when its single-feature rate is strictly lower than the previous row and the two
rows share a non-empty model and a non-empty tool list. A v1 record is printed and not compared. The
command still exits success when every file parses. The count of drops is written to stderr.

## Adding a task

1. Write `bench/agent_tasks/<id>.toml` (format: `docs/formats/agent-task.md`). Pick a `setup.target`
   that has the plugins the task needs. A task uses only methods that exist; the call budget is the
   oracle's length plus some slack.
2. Write `bench/agent_tasks/<id>.oracle.jsonl`: the calls a careful agent would make.
3. Make the checks about the world, not about the calls: a count of entities, a position, a
   `play.expect` result, a validation result. A check that a lazy or empty run also satisfies is a bug.
4. Run `cargo xtask agent-bench --oracle --task <id>` (must pass) and
   `cargo xtask agent-bench --oracle --empty --task <id>` (must fail). Develop calls with
   `cargo xtask agent-bench --probe <target> < calls.jsonl`, which runs a JSONL file of calls against
   a fresh target and prints every answer.
5. Keep the single-feature set at 25 and the spread over scene, terrain, materials, lighting, UI, audio,
   navigation, physics, sequencer and scripting. A capstone uses `format_version = 2` and
   `kind = "capstone"` and is not one of the 25.

A task that needs an agent method that does not exist is dropped from the set and the method is
listed as a gap; it joins when the method lands.

## What is not covered

- No live screenshot task: the targets have no renderer, so the shipped checks read engine state. The
  `pixel_region` predicate is implemented and unit-tested on a generated PNG (see
  [Screenshot checks](#screenshot-checks)). `image_differs` is for a windowed target.
- The conformance of `regia mcp` itself is a separate test, `cargo test -p regia_cli --test
  mcp_conformance` (handshake, tool list, error mapping, resources, cancellation). It runs over
  stdio. An HTTP conformance run needs an HTTP client crate (`reqwest`) that is not approved.

## The tasks

| Task | What it asks | Areas | Target | Checks |
|---|---|---|---|---|
| `accessible-ui-profile` | Set up an accessible compact UI | ui | `ui` | 3 |
| `ball-lands-on-floor` | Drop a ball and let it come to rest | physics, scene | `physics` | 2 |
| `campfire-emitter` | Give the campfire a looping sound emitter | audio, scene | `audio` | 4 |
| `clearcoat-car-paint` | Author a red clear-coated car paint material | materials | `materials` | 5 |
| `close-the-gate` | Close the corridor with a navigation obstacle | nav | `nav` | 2 |
| `collect-the-coins` | Collect ten coins, show the score, and clear the level | scene | `scene` | 4 |
| `crates-in-the-zone` | Put exactly three crates inside the trigger zone | physics, scene | `physics` | 2 |
| `despawn-debug-markers` | Remove the debug markers, keep the spawn points | scene | `scene` | 2 |
| `door-and-key` | Open a door with a key and reach the goal | scene | `scene` | 4 |
| `door-functional-test` | Open the door and prove it with a functional test | scripting, scene | `scripting` | 3 |
| `duck-the-music` | Duck the music bus and mute the ambience | audio | `audio` | 3 |
| `elevator-halfway` | Park the elevator halfway with a sequence | sequencer, scene | `sequencer` | 2 |
| `exposure-and-saturation` | Brighten the level look and mute its colors | lighting | `lighting` | 2 |
| `fix-the-broken-material` | Fix the broken reference in a material graph | materials | `materials` | 3 |
| `flatten-a-building-pad` | Raise a building pad on the terrain | terrain | `terrain` | 3 |
| `golden-hour-sun` | Make the sun lower and warmer | lighting, scene | `lighting` | 3 |
| `halve-the-lamps` | Dim the three lamps to half | lighting, scene | `lighting` | 4 |
| `hero-slides-in` | Slide the hero in with a sequence | sequencer, scene | `sequencer` | 3 |
| `lamp-row` | Extend one street lamp into a row of five | scene | `scene` | 3 |
| `light-theme-large-text` | Switch the UI to the light theme with larger text | ui | `ui` | 2 |
| `move-player-to-spawn` | Put the player at Spawn Point B, facing east | scene | `scene` | 2 |
| `reopen-the-route` | Reopen a blocked route | nav | `nav` | 2 |
| `scatter-rocks-off-road` | Scatter thirty rocks on the terrain, none on the road | scene, terrain | `terrain` | 3 |
| `settle-the-crates` | Drop five crates and let them all fall asleep | physics | `physics` | 2 |
| `storm-wind` | Set a strong wind blowing along Z | terrain | `terrain` | 3 |
| `tile-grid` | Lay a 3 by 3 floor of tiles | scene | `scene` | 3 |
| `wall-blocks-the-ray` | Build a wall in the path of a ray | physics, scene | `physics` | 2 |

The areas cover scene editing, terrain, materials, lighting, UI, audio, navigation, physics, sequences and scripting.
