# Crowd files from a tool

This page is for programs outside the engine that write crowd content: behavior graphs, motion trees, placements and
archetypes. It gives the version field, the required fields and a minimal valid file of each format, and the command a
tool runs before it hands a file over. The complete schemas and limits are in
[the crowd format document](../../docs/formats/crowds.md).

| File | Format name | What it holds |
|---|---|---|
| `.crowdbrain.ron` | `crowd-brain` | A fuzzy-logic decision graph: inputs, terms, rules, outputs |
| `.motiontree.ron` | `crowd-motion-tree` | Motion states, transitions, additive layers, slope adaptation |
| `.crowdplace.ron` | `crowd-place` | Where agents appear: areas, splines, grids, formations and single locators |
| `.crowdarchetype.ron` | `crowd-archetype` | One kind of agent: skeleton, meshes, clips, gaits and bake settings |
| `.crowdbake.bin` | `crowd-bake` | Baked clip textures and impostors. The engine writes this file; tools do not |

These are file formats only so far. The engine reads, checks and writes the files; the crowd runtime that plays them is
separate work.

## What is stable, and when

- **The shape** of the files is fixed: the fields, their names and their defaults are those of this page and of the
  format document.
- **The schema hash** of each format is recorded in `docs/formats/format-hashes.ron`. It is fixed before the v0.9.6
  release.
- **The freeze** is Sunday, 2027-01-10 (format batch 4). From then on, a change needs a new `format_version` and a
  migrator, and a version 1 file keeps loading.
- **The runtime and its API** are stable from the v0.9.6 release. If the crowd runtime misses that release, this date
  moves with it.

## Rules for every file

- The text is [RON](https://github.com/ron-rs/ron), UTF-8, at most 1 MiB (`.crowdplace.ron`: 8 MiB). `//` comments are
  accepted; the engine's writer does not keep them.
- `format_version: 1` is required. The loader reads it first and refuses any other number with the `*_version` code.
- An unknown field is an error, so a misspelled name does not pass silently. An optional field that is missing takes its
  default.
- An optional value that is present is written `Some(...)`: `tier: Some(Gameplay)`.
- A number is finite. A name is 1 to 64 bytes. A path is relative to the project, uses `/` and has no `..`.
- The order of fields does not matter. The order of entries does: rules, generators and mesh levels are read in file
  order.

## Check a file before you hand it over

The command line needs no running editor or game:

```sh
regia crowd check assets/ai/troop.crowdbrain.ron assets/anim/humanoid.motiontree.ron
regia crowd check --json assets/crowds/plaza.crowdplace.ron
```

A good file prints `ok <file>: <format> v1 "<name>"`. A bad one prints `error <file>: <code> at <field>: <message>`, and
the command exits non-zero when any file has an error. `--json` prints a list of the reports described below.

A tool that is connected to a running engine calls `crowd.validate` with a project file, or with a text that is not saved
yet:

```json
{"method":"crowd.validate","params":{"path":"assets/ai/troop.crowdbrain.ron"}}
{"method":"crowd.validate","params":{"format":"crowd-motion-tree","text":"(format_version: 1, name: \"walker\", states: [(name: \"locomotion\", kind: Locomotion)])"}}
```

Both give the same report:

| Key | Meaning |
|---|---|
| `path` | The file as you gave it; `null` for a text |
| `ok` | Whether the engine loads it |
| `format`, `format_version`, `name` | What was read; `format_version` and `name` are `null` when it does not load |
| `canonical` | Whether the bytes are exactly what the engine's writer produces. `false` is not an error |
| `errors` | The first problem, as `{code, path, message}`; empty when `ok` is `true` |

A file that does not load is an answer with `ok: false`, not a protocol error. A missing parameter, an unknown `format`,
`path` and `text` together, or a path outside the project is a protocol error (`invalid_params`). The check reads one
file at a time: it does not test whether the paths inside it exist, or whether a brain's actions are states of a motion
tree.

`regia upgrade-project` lists crowd files too. It leaves version 1 files unchanged.

## Behavior: `.crowdbrain.ron`

Required: `format_version`, `name`, `inputs`, `outputs`, `rules`. Optional: `description`, `seed`, `commitment_bonus`,
`min_activation`, `default_action`, `default_goal_mode`, `vars`.

```ron
(
    format_version: 1,
    name: "walker",
    inputs: [
        (
            name: "threat",
            channel: "threat_distance",
            terms: [
                (name: "near", shape: RampDown(8.0, 20.0)),
                (name: "far", shape: RampUp(15.0, 40.0)),
            ],
        ),
        (name: "waving", channel: "action.wave", terms: [(name: "yes", shape: RampUp(0.0, 1.0))]),
    ],
    outputs: [
        (name: "action", target: Action, defuzz: WinnerTakeAll),
        (name: "speed", target: DesiredSpeed, max: 4.0, default_value: 1.4),
    ],
    rules: [
        (when: Term("threat", "near"), then: [Action("locomotion"), Scalar("speed", 4.0)]),
        (when: Term("threat", "far"), then: [Action("wave"), Scalar("speed", 0.0)]),
        (when: AndMin([Term("waving", "yes"), Term("threat", "near")]), then: [Action("locomotion")]),
    ],
)
```

- An input reads one `channel`: a built-in one such as `threat_distance`, `crowd_density` or `time_in_action`,
  `var.<name>` for a variable in `vars`, `action.<name>` (`1.0` while that is the current action) or `goal_mode.<Mode>`.
  [Spec 146 § 3.2](../../docs/specs/146-crowd-agents.md) lists the built-in channels.
- `Action` and `GoalMode` outputs need `defuzz: WinnerTakeAll`. `Scalar` sets an output with the default method. `Term`
  sets one with `defuzz: MamdaniCentroid16`, which also needs `terms`.
- An action name is a state of the motion tree the agent uses. `locomotion` is always known.

## Motion: `.motiontree.ron`

Required: `format_version`, `name`, `states`, and in a state `name` and `kind`. Optional: `default_state`, `terrain`,
`sync_markers`, `transitions`, `additive_layers`. `default_state` is `locomotion`, so a tree without a state of that name
has to set it.

```ron
(
    format_version: 1,
    name: "walker-motion",
    states: [
        (name: "locomotion", kind: Locomotion),
        (name: "wave", kind: Action(variants: [(clip: "wave")])),
    ],
    transitions: [
        (from: Any, to: "locomotion"),
        (from: State("locomotion"), to: "wave", duration_s: 0.3),
    ],
)
```

`clip` names are clips of the archetype, not file paths.

## Placement: `.crowdplace.ron`

Required: `format_version` and `name`. `generators` and `locators` are optional lists. A generator needs `archetype` and
`kind`; a locator needs `position` and `archetype`.

```ron
(
    format_version: 1,
    name: "square",
    generators: [
        (
            archetype: Single("walker"),
            kind: Area(polygon: [(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]),
        ),
        (
            archetype: Single("walker"),
            kind: Formation(anchor: (30.0, 0.0, 0.0), source: Wedge(spacing: 2.0), member_count: 7),
        ),
    ],
    locators: [(position: (10.0, 0.0, -4.0), archetype: "walker")],
)
```

- Positions are meters with +Y up. A polygon is a list of X and Z pairs; do not repeat the first point at the end.
- Write `JitteredGrid`, `Ring`, `Line` and `Wedge` with their field names: `Ring(radius: 4.0, spacing: 1.5)`. The form
  without names is refused with `crowd_place_invalid`.
- `archetype` is the `name` inside a `.crowdarchetype.ron`. `ByTag("civilian")` picks among archetypes with that tag.

## Archetype: `.crowdarchetype.ron`

Required: `format_version`, `name`, `skeleton`, `meshes`, `clips`, `gaits`, and in a clip `name` and `source`. Optional:
`sync_markers`, `motion_tree`, `brain`, `tint_mask`, `bake`, `tags`.

```ron
(
    format_version: 1,
    name: "walker",
    skeleton: "chars/walker.glb",
    meshes: [(mesh: "chars/walker.glb", screen_size: 0.0)],
    clips: [
        (name: "walk", source: (path: "anim/walk.glb")),
        (name: "wave", source: (path: "anim/gestures.glb", take: Some("wave")), loop: false),
    ],
    gaits: [(clip: "walk")],
)
```

- `meshes` go from the most detailed to the least, and each `screen_size` is lower than the one before.
- A gait without `speed_mps` is measured from the clip's root motion. Write `speed_mps: Fixed(1.4)` for a clip without
  root motion.

## Error codes

| Code | Meaning |
|---|---|
| `crowd_brain_version`, `crowd_motion_version`, `crowd_place_version`, `crowd_archetype_version`, `crowd_bake_version` | `format_version` is not one this build reads |
| `crowd_brain_parse`, `crowd_motion_parse`, `crowd_place_parse`, `crowd_archetype_parse` | Not valid RON, an unknown field, or a missing required one |
| `crowd_brain_invalid`, `crowd_motion_invalid`, `crowd_place_invalid`, `crowd_archetype_invalid`, `crowd_bake_invalid` | A value is out of range or does not fit the rest of the file; `path` names the field |
| `crowd_bake_magic` | A `.crowdbake.bin` that does not start with `RCBK` |
| `crowd_file_format` | The file name has none of the five suffixes |
| `crowd_file_io` | The file cannot be read |

## For engine code

The loaders are `regia_ai::crowd_brain::CrowdBrainDef`, `regia_animation::crowd_motion::CrowdMotionTreeDef`,
`regia_framework::crowd_placement::CrowdPlacementDef`, `regia_animation::crowd_archetype::CrowdArchetypeDef` (each with
`from_ron`, `validate` and `to_ron_string`) and `regia_asset::crowd_bake::CrowdBake` (`from_bytes`, `to_bytes`). The
check itself is `regia_agent::crowd_files::check_crowd_file`.
