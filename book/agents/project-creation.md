# Project creation: template, gameplay, starter, platforms, seat, name (agents)

A new project is six choices, asked in this order everywhere: the editor's New project wizard, `regia new` and the
agent methods below. `regia_templates::create_project` owns shared request validation, rendering and
transactional writes. The CLI re-exports its request and keeps `create` / `create_with_progress` wrappers;
the editor supplies its engine source to the same creator. Editor progress includes a local seeded
`Cargo.lock`; CLI library progress retains its template-file sequence, with pinning and lock seeding finalized
by the command (spec 143 § 3).

| Choice | Values | Default |
|---|---|---|
| template | an id or alias from `project.templates` | `first_person` in the wizard and on the `regia new` prompt; `blank` for `regia new <name>` and the agent methods |
| gameplay | `visual`, `rust` | the template's first variant |
| starter | `on`, `off`, or a starter pack id | on when the template has a starter pack |
| platforms | `linux`, `windows`, `macos`, `android`, `ios`, `deck`, `web` (only those the template builds for) | the host OS |
| seat | `drive`, `assist`, `off` | `assist` |
| name | a display name; the folder and crate name are its snake_case form | `My Game` |

## What the choices write

`Regia.toml` gets:

```toml
[project]
gameplay = "rust"

[platforms.linux]
enabled = true

[platforms.android]
enabled = false

[starter]
pack = "core"

[agent]
seat = "assist"
```

Every platform the template lists gets an `enabled` line; the chosen ones are `true`. `[starter]` is left out when
starter content is off. The pack is checked against the engine checkout's `starter-content/<pack>/pack.ron` (a
warning says so when the engine is not a local folder). Creation records the pack; it does not copy the pack's
files into the project (`content.starter_list` lists what the pack holds).

## Gameplay

`gameplay` picks how the game's rules are written: `visual` (logic graphs and kit nodes) or `rust` (the game crate's
code). Every template this engine ships is Rust-only, so `visual` answers `gameplay_unavailable` for now.

## Starter content

`starter` on uses the template's pack (`core` for First Person, Third Person and Top Down), or `core` / `core_2d`
when the template has none. A pack id names a pack directly.

## Platforms

`platforms` is the list of targets the project builds for. A platform the engine does not know, or one the template
does not build for (`quick` and `net_game` have no `android` or `ios`), answers `platform_unknown`. The wizard
shows each platform's last `regia doctor` result from the Platforms window when it has one ("ready" or "setup
needed"), and "not checked" otherwise: `regia doctor --platform <name>` checks it.

## Agent seat

`seat` is how far an assistant may act in the project (spec 143 § 5.1): `drive` edits directly, `assist` proposes
changes for the maker to review, `off` has no assistant seat. Creation only records the seat; the editor's seat
enforcement and the commands that change it later are described with spec 143 § 5.

## Methods

`project.templates` (read) lists every template descriptor:

```text
project.templates {}
```

The result:

```json
{ "templates": [{ "id": "first_person", "title": "First Person", "summary": "…", "kind": "game",
  "dimension": "3d", "gameplay": ["rust"], "gallery": true,
  "platforms": ["linux", "windows", "macos", "android", "ios", "deck"], "starter_default": "core",
  "thumbnail": "/home/me/regia/crates/regia_templates/templates/first_person/assets/thumbnail.png",
  "thumbnail_exists": false, "editor": true }],
  "engine": "/home/me/regia" }
```

`thumbnail` is an absolute path inside the engine checkout (null without one); `thumbnail_exists` says whether the
file is there. `editor` is false for `quick`, which only `regia new --template quick` creates.

`project.new { name, path?, parent?, template?, gameplay?, starter?, platforms?, seat? }` (edit_scene) creates the project and
does not open it:

```text
project.new { "name": "My Game", "path": "/home/me/games", "template": "first_person", "starter": "on", "platforms": ["linux", "windows"], "seat": "assist" }
```

The result:

```json
{ "root": "/home/me/games/my_game", "crate_name": "my_game", "id": "com.regiaengine.my_game",
  "warnings": [], "seat": "assist" }
```

`editor.new_project` takes the same params, creates the project and opens it with its startup level; its result adds
`warning` (the project or its startup level did not open). `starter` may also be a boolean; `platforms` may be an array or a comma
list.

Both methods accept `parent` as an alias for `path`. When both are supplied their strings must match; conflicting
values return `invalid_params` before any files are written.

```text
editor.new_project { "name": "My Game", "path": "/home/me/games", "template": "third_person", "gameplay": "rust", "starter": true, "platforms": "linux,android", "seat": "drive" }
```

| Code (`data.code`) | When |
|---|---|
| `template_not_found` | the template id or alias is not one of `project.templates` |
| `template_unavailable` | the editor cannot create this template (`quick`) |
| `name_invalid` | the name has no letter or digit to make a crate name from |
| `target_exists` | the project folder already exists and is not empty |
| `starter_pack_missing` | the starter pack is not in the engine checkout |
| `gameplay_unavailable` | the template does not offer the gameplay variant, or the word is not `visual` or `rust` |
| `platform_unknown` | the platform is unknown, or the template does not build for it |
| `seat_invalid` | the seat is not `drive`, `assist` or `off` |
| `invalid_params` | `path` and `parent` specify conflicting directory strings |
| `location_not_writable` | the engine checkout cannot be found or a project file could not be read or written; failed writes roll back the scaffold |

Nothing is written when a choice is refused. If opening fails after creation, `editor.new_project` returns the
created root and an open warning; it retains the successfully generated project.

## The wizard

Launching the editor without a project shows the project browser; New project has three pages.

1. **Template**: a card per template with its thumbnail (loaded when the card is first drawn) and summary. **3D** and
   **2D** filter by dimension; **More** adds the templates outside the curated set (Top Down, Net Game). Left and
   Right move the highlight; Enter picks the template and goes to the next page.
   An empty gallery disables Next. Hiding More restores a visible gallery selection.
2. **Options**: gameplay, starter content, platforms with their doctor result, and the agent seat. Each has one line
   of explanation and a **Learn more** link to this page.
3. **Name and folder**: the project name, the parent folder (**Browse…** opens the folder dialog), then **Create
   project**, which creates the project and opens its startup level.

The editor's file progress includes the seeded `Cargo.lock`. If any file write fails, the partial project is
removed; a preexisting empty target folder is restored to empty.
`regia new` also restores the target when engine re-pinning or lockfile seeding fails after scaffolding.

Every wizard control is either a param of `editor.new_project` / `project.new` or view-only (the page buttons and the
gallery filters); the agent-parity allowlist classifies each one.

## `regia new`

`regia new <name>` takes `--template`, `--gameplay`, `--starter on|off|<pack>`, `--platforms a,b` and `--seat`.
`regia new` without a name on a terminal asks the six questions in order; Enter takes the default shown in
brackets, and a refused answer is explained and asked again. Without a terminal it never asks: the name is required.

## Tests

`cargo test -p regia_editor --test new_project_wizard`, `cargo test -p regia_cli --test new_project_wizard`,
`cargo test -p regia_templates --lib creation::`.
