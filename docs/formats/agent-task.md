# agent-task: agent benchmark task v1 and v2

Files: `bench/agent_tasks/<id>.toml` and `bench/agent_tasks/<id>.oracle.jsonl`.
Library: `xtask::agent_bench` (`parse_task`, `parse_oracle`, `evaluate`). Command: `cargo xtask agent-bench`.
Guide page: `book/agents/agent-benchmark.md`. Decision: ADR-2621. Spec: `docs/specs/23-agent-native.md` § 8.

A task is a request for a model, the world it starts in, and the criteria that say it was done. The criteria
are protocol queries judged by predicates, so a run needs no human and no model to be scored.

```toml
format_version = 1
id = "rocks-off-the-road"
title = "Scatter thirty rocks, none on the road"
prompt = "Place 30 rocks on the ground between x = -40 and x = 40. Keep every rock at least 3 m from the road."
features = ["scene", "physics"]
crates = ["regia_agent", "regia_physics"]
call_budget = 12

[setup]
target = "physics"

[[setup.call]]
method = "scene.spawn"
params = { name = "Road marker", components = { Transform = { translation = [0.0, 0.0, 0.0] } } }
save = { road = "/entity" }

[[check]]
name = "thirty rocks"
method = "scene.query_entities"
params = { name = "Rock*", limit = 200 }
pointer = "/entities"
expect = { kind = "count_range", min = 30, max = 30 }
```

| Field | Meaning |
|---|---|
| `format_version` | 1 or 2. Any other value fails with `format_version N is not supported`. A file uses 2 only when it sets `kind`, `time_budget_s`, or a `pixel_region` check. A v1 file that sets one of those is refused. |
| `id` | Lowercase ascii, digits and `-`; equal to the file stem. |
| `title`, `prompt` | One line for the report; the natural-language request the model gets. |
| `features` | Areas the task exercises: `scene`, `terrain`, `materials`, `lighting`, `ui`, `audio`, `nav`, `physics`, `sequencer`, `scripting`. At least one. |
| `crates` | Engine crates whose features it needs. Informational. |
| `call_budget` | The most protocol calls a model may use. The oracle has to fit it. |
| `kind` | `feature` (the default, and what a v1 file reads as) or `capstone`. Setting it requires `format_version = 2`. |
| `time_budget_s` | Optional soft wall-time budget in seconds, at least 1. Going over it is listed in the report and is not a failure. Setting it requires `format_version = 2`. |
| `setup.target` | The headless target to start (below). |
| `setup.call` | Calls that build the starting world, run once before the model. `save = { name = "/json/pointer" }` binds a result value as `"$name"` for later calls. |
| `check` | One or more criteria; every one must hold. |
| `check.method`, `check.params` | The read-only protocol query. |
| `check.pointer` | JSON pointer into the result (`""` is the whole result). |
| `check.expect` | A predicate, below. |

## Predicates

| `kind` | Fields | Holds when |
|---|---|---|
| `equals` / `not_equals` | `value` | The value at the pointer equals (differs from) `value`; `1` equals `1.0`. |
| `count_range` | `min`, `max` | The array (object, string) has `min..=max` items. |
| `number_range` | `min`, `max` | The number is within the range. |
| `within_distance` | `point = [x, y, z]`, `max` | The `[x, y, z]` position is at most `max` m from `point`. |
| `exists` / `absent` | none | The pointer resolves to something (nothing, or `null`). |
| `contains` | `text` | The string contains `text`, or an array item equals it. |
| `image_differs` | none | The value (usually a screenshot's `png_base64`) differs from what it was when the setup ended. |
| `pixel_region` | `region`, `background = [r, g, b]`, `tolerance`, `min_fraction` | At least `min_fraction` of the pixels in `region` differ from `background` by more than `tolerance` on some channel. `region` is `{ normalized = [x, y, w, h] }` with each component in `0..=1`, or `{ pixels = [x, y, w, h] }`. Exactly one of those. The value at the pointer is a base64 PNG string or an object with `png_base64`. The rect is clamped to the image; a clamp that leaves no pixels fails. Requires `format_version = 2`. |

## Targets

| `target` | The app has |
|---|---|
| `scene` | Minimal plugins, the scene plugin and the agent server: entities, components, spawn and edit, play and expect. |
| `physics` | The scene target plus the physics plugin: bodies, colliders, ray casts, overlaps. |
| `nav` | The scene target plus a flat 8 m by 8 m navigation mesh (x and z from -4 to 4) and its obstacle set. |
| `audio` | The scene target plus the audio plugin on a headless device: buses, emitters, zones. |
| `sequencer` | The scene target plus sequence players (`sequence.player`). |
| `lighting` | The scene target plus the level settings (`level.get_look` / `level.set_look`) and the directional, point and spot light components. |
| `materials` | The scene target plus the material graph library: `material.graph_*`, `material.compile`. |
| `terrain` | The scene target plus the terrain plugin and a flat 64 m by 64 m terrain (65 by 65 samples, 0 to 20 m of height range) at the origin. |
| `ui` | The scene target plus the runtime UI (code-only, no window) hooked to the agent: `ui.*`. |
| `scripting` | The scene target plus script slots, tags, coroutines and the functional test runner (`scripts.*`, `tags.*`, `coroutines.list`, `functest.*`). |

## Oracle files

`<id>.oracle.jsonl` holds one JSON call per line: `{"method": "scene.spawn", "params": {...}, "save": {"rock": "/entity"}}`.
Lines starting with `#` and empty lines are skipped. `"$rock"` (a string that is exactly `$name`) in a later `params` is
replaced by the saved value. The oracle plays after the setup; its length must not exceed `call_budget`.

Migration: a v1 file reads as v2 with `kind = "feature"` and no time budget. There is no byte rewrite.
`task_migration_sources()` returns `[1]`. `cargo xtask check-formats` records the v2 hash
(`docs/specs/12-assets.md` § 4a). Task files live in the engine repository, not in user projects, so
`regia upgrade-project` is not involved.

## Score record

`bench/agent_scores/<YYYY-MM-DD>-<model>.json` is the `--json` report of `cargo xtask agent-bench --score`.
New reports use `format_version` 2. A v1 record still reads. The record is not a separate frozen content
format: there is no `agent-score` row in `docs/formats/format-hashes.ron`.

v2 adds, on the report: `regia_version`, `tool_list` (`full`, `compact`, or `toolsets:<names>`), `client`,
`model`, `host_class`, `tokens_in`, `tokens_out`, `wall_ms`, and the single-feature and capstone pass counts
and rates. A total is present only when every task reported that count. On each task: `kind`, `wall_ms`,
`errors` (`0` is a real count; absent means not reported), `tokens_in`, `tokens_out` (absent when the client
does not report them, never 0), and `time_note` when the soft budget was exceeded. The 80% bar is
`feature_rate` (a v1 record uses its stored `success_rate`). Capstones do not move that bar.
