# Large-project editor soak

The large-project soak checks that the editor survives a big project. It generates a synthetic
project with fixed counts, opens it in the real headless editor, makes a fixed list of agent calls,
and counts crashes. The counter must stay at 0 (plan § 2.4 stabilization, M18; ADR-11220).

The soak is a test tool (a library module and an acceptance test), like the
[replay soak](replay-soak.md). It is not a runtime feature, so it adds no agent-protocol method. It
is a client of the existing `editor.*` methods, and an agent can run it the same way: start the
test and read the JSON report it prints.

## Run it

```sh
cargo test -p regia_editor --test large_project_soak -- --nocapture
```

The test needs no GPU: the editor runs with `--headless --no-gpu`. It prints one
`[large_project_soak] {...}` line per run with the report below.

## What it does

1. **Generate.** `regia_editor::large_project_soak::generate_project` writes the project into a
   `unique_temp_dir`. `ProjectSpec::STANDARD` has 20 000 asset files in 200 folders and 4 levels.
   Each level has 10 000 entities: 10 roots and 6 children per parent, breadth first. Names, GUIDs
   and translations come from the indices only, so two runs write the same bytes. The generator
   refuses a directory inside a git checkout (`soak_root_in_repo`). The project is never copied into
   a source tree. The test deletes it at the end.
2. **Open and run.** `run` starts `regia-editor --headless --no-gpu --project <dir>`, waits for its
   ready line and connects through the project's agent endpoint. The editor's home and stderr logs
   go under `<dir>/.regia/soak/`.
3. **The fixed command list** (`command_list`): `agent.hello`, `editor.headless_status`,
   `editor.content_index` (refresh), `editor.list_assets`. Then, for every level: `editor.open_level`,
   `editor.headless_status`, `editor.outliner_rows` at the top, the middle and the end,
   `scene.query_entities` by name, `editor.content_index` search, `editor.list_assets`,
   `editor.search`, `editor.spawn` of a marker, `editor.undo`, `editor.redo`, `editor.save_level`.
   Last: a content search, a status check and `agent.shutdown`.
4. **Count.** A crash is any of these: the editor process ends during the run, its connection
   dies, a call is unanswered past the hang bound, or the exit status after `agent.shutdown` is not
   0. After a crash the driver starts a new editor and goes on with the next step, so one crash
   never hides a second one. Internal errors (`-32603`), other RPC errors (by code) and
   `panicked at` lines in the editor's stderr are counted beside the crash counter.

No verdict reads the clock. Steps are counted, not timed. The hang bound (10 minutes by default)
stops a wedged editor; it does not judge a slow one. `elapsed_ms` is a recorded measurement only.

The second test proves the counter. It plants a kill of the editor after the first level opens. The
report must show exactly one crash at the next call, a second launch, and the rest of the list
run to the end.

## Report

| Field | Meaning |
|---|---|
| `passed` | every step ran, every call answered a result, every counter is 0 |
| `planned`, `steps_run` | steps in the list, steps the driver reached |
| `ok` | calls that answered a result |
| `crashes`, `crash_log` | the crash counter; each crash's step index, label and what was seen |
| `internal_errors` | calls that answered `-32603` |
| `errors` | other RPC errors, by `data.code` |
| `logged_panics` | `panicked at` lines in the editors' stderr |
| `launches` | editor processes started (1 in a clean run) |
| `exit_code` | the last editor's exit code |
| `aborted` | why the run stopped early, if it did |
| `elapsed_ms` | wall time, recorded only |

## Error codes

| Code | When |
|---|---|
| `soak_root_in_repo` | the project directory is inside a git checkout |
| `soak_io` | writing the generated project failed |
| `soak_editor_start` | the editor did not start, did not print its ready line within the hang bound, or the launch limit (`max_launches`, default 8) ran out |

## See also

- [Panel timings](editor-panel-timings.md): the per-panel cost of large lists inside the windowed
  editor (the egui side, which this soak does not draw).
- [Replay soak](replay-soak.md).
