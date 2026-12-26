# Live edit: a running game in the Outliner and Inspector, and the live link

The Outliner and the Inspector can show more than the edit world (`docs/specs/19-editor.md` § 4,
ADR-7833). A **source switch** at the top of both panels lists:

| Source id | What it shows |
|---|---|
| `edit` | The edit world (the level being authored). |
| `play` | The in-process play world, while play runs (the panels' default during play). |
| `launch` | A running standalone launch (`editor.launch`). The launch gives the game its own agent directory, `<project>/.regia/launch/agent-<id>`, in `REGIA_AGENT_DIR`; a game built with the agent feature advertises its endpoint there. |
| `pie-server`, `pie-client-<k>` | The children of a separate-process PIE session (their agent directories). |
| `attached-<n>` | A runtime attached by a host through `regia_editor::remote_world::attach` (an agent directory). |

A runtime is reached through its **own agent server**, with the same client `regia agent call` uses:
the endpoint and token are read from its agent directory and only a loopback endpoint is dialled. The
editor reads it with the runtime methods `scene.query_entities` and `scene.get_entity` and writes it
with `scene.apply_edits`; the runtime's permission profile applies (a game whose `.regia/agent.toml`
withholds `edit_scene` refuses the writes, and the panel shows the refusal).

With a runtime selected, a banner says the changes are not saved: the runtime's world is not the level
on disk.

- **Remote Outliner.** A tree: one row per entity (its name and kind) under its parent, from the
  `parent` each `scene.query_entities` row names (a child whose parent is not on the pages read shows
  at the root). 200 rows a page; **More** reads the next page (at most 50 pages). The tree is read
  again at most every 500 ms while a panel shows it. The rows are keyboard rows: Tab reaches them, Up
  and Down move, Enter or Space selects, Ctrl+Enter (or Ctrl+click) adds to the selection, Left hides
  a row's children (or, on a row without open children, moves to its parent), Right shows them.
  **Show or hide children** does the same for the selected row. Which rows are collapsed is kept per
  source for the editor session (switching to another source and back keeps it).
- **Remote Inspector.** The selected entities' components as `scene.get_entity` gives them. Numbers
  are drag fields (or type a value and press Enter), switches are checkboxes, text is a text field
  (an asset path is text too: type the project-relative path), and a field whose type the editor knows
  as an enum is a choice of its variants (`Mode: Fixed`; a variant carrying data shows the choice, then its
  fields). An edit writes the whole component, with the field changed, on **every selected entity
  that has the component**, in one `scene.apply_edits` transaction, and reads them back. **One
  gesture is one transaction**: a number dragged over many frames, or text typed into a field, is
  shown at once and sent when the drag ends or the field is left (Enter or Tab).

Remote calls never run on the editor thread. Each connection has its own thread that dials the
runtime and runs the calls in order, fed by a queue of at most 8 jobs; the panels queue a read or an
edit and draw what came back, so a slow or stopped runtime never stalls the editor. A full queue
drops a read (the next frame asks again) and keeps an edit for the next frame. The agent methods
queue their call and wait for its answer (at most 30 s, the jobs before it included). Each call has a
2 s read timeout; a connection that fails shows its error on the panel and is retried at the next
read.

## Live link

**Live link** (off by default) mirrors edits made in the edit world into the running session, one
way, by **entity guid**: the runtime selected in the source switch, else the play world while play
runs. Turn it on with the **Live link** toggle beside the source switch (shown while a session runs)
or `editor.live_link { on: true }`. It starts from the edit world as it is then; later edits are
mirrored at most every 50 ms (a drag sends at most 20 updates a second, under a runtime's default
limit of 50 mutating calls a second):

- a changed component of a level entity (a property set in the Inspector, a gizmo drag, an undo) is
  written whole to the session's entity with the same guid;
- an entity created in the edit world is spawned in the session with its components and its guid,
  under the session's entity with its parent's guid (a parent created in the same pass is spawned
  first, and the child finds it through the mapping that spawn recorded); a parent the session lacks
  is listed as a conflict and the child is spawned at the root. One the session already has (an
  undone delete) gets its components written instead;
- an entity moved under another parent (or out to the root) in the edit world is moved the same way in the session
  (`reparent`): the new parent is found by its guid, as for a spawn, and a parent the session lacks is listed as a
  conflict; in a launched runtime the move is its `scene.reparent`;
- an entity deleted in the edit world is despawned there with its children.

Only level entities take part: entities with an `EntityGuid` that are not editor scaffolding
(`EditorOnly`). Engine-kept components (`GlobalTransform`, visibility, hierarchy relationships,
`EntityGuid`, `LevelMember`) and editor-only types are never sent. Nothing flows back: a change the
game makes stays until the same component changes again in the edit world.

An edit whose entity the session lacks (the game despawned it, or it never had it), or one the session
refuses, is not made and is listed as a **conflict** (the panel shows "N not mirrored", the list is in
the tooltip and in `editor.live_link`). When the session ends (play stops, the launch ends) the link
turns off.

Into a runtime, a pass runs on the connection's thread: one pass is in flight at a time, and edits
made meanwhile go with the next pass (the change ticks keep them). `editor.live_link` waits for the
pass in flight before it answers, so `pushed` and `conflicts` are current.

## `editor.remote_sources`

Read-only. No params. Returns `{ current, sources: [{ id, label, kind, remote, agent_dir }] }`:
`current` is the source the panels show now; `kind` is `edit`, `play`, `launch`, `device`,
`pie_process` or `attached`. `device` (id `device`, label "Device game <id> (<serial>)") is the game an
Android launch runs on a device, listed while its dev transport is open (ADR-8472): the editor reaches
it through the host port `adb forward` gives the game's agent port, with the one-time token the launch
handed the game in its intent. Selecting, inspecting, editing and the live link work as for `launch`.

## `editor.remote_select`

Read-only (it changes only what the panels show). Params: `source` (a source id; default keep the
current one), `entities` (runtime entity ids to select; a runtime source only), `add` (with
`entities`: toggle them in the selection), `pages` (pages of 200 rows to read, default 1, at most
50), `collapse` / `expand` (entity ids whose children the remote Outliner hides or shows again; kept
per source, the agent route of **Show or hide children**). Returns the remote view; `entities` lists
every row read in tree order (a collapsed row's children included) with its `parent` and `depth`,
`collapsed` the current source's collapsed rows:

```json
{ "source": { "id": "launch", "label": "Launched game 3", "kind": "launch", "remote": true,
              "agent_dir": "/home/me/game/.regia/launch/agent-3" },
  "connected": true, "error": null, "pages": 1,
  "entities": [{ "entity": 4294967301, "name": "Crate", "kind": null, "parent": null, "depth": 0 },
               { "entity": 4294967302, "name": "Lid", "kind": null, "parent": 4294967301, "depth": 1 }],
  "collapsed": [],
  "selection": [4294967301],
  "inspected": [{ "entity": 4294967301, "components": { "Transform": { "translation": [1.0, 0.0, 0.0], "...": "..." } } }] }
```

## `editor.remote_set`

Mutating, permission `play`. Params: `component` (the short name `editor.remote_select` shows, such
as `Transform`), `path` (the field inside the component's value: `translation/1`, `translation.y`,
`color[2]`; default the whole value), `value`. Sets it on every selected runtime entity that has the
component and reads them back. An assistant needs the `drive` seat ([Agent seat](agent-seat.md)). Returns
`{ applied, entities, values: [{ entity, value }] }`.

## `editor.live_link`

Mutating, permission `play`. Params: `on` (turn the link on or off; omitted: answer the status).
Returns `{ on, session, target, pushed, conflicts: [{ guid, name, op, component, reason }] }`:
`session` is where edits would go now (`play` or a source id), `target` where the last pass wrote,
`pushed` the edits made so far, `op` one of `set`, `spawn`, `reparent`, `despawn`.

## Branch actions

The remote Outliner's row menu (a secondary click on a runtime row) and the buttons under the tree
offer **Save branch as prefab** and **Copy path** for a running game's entity. The remote panels also
say that edits to a running game are lost when it stops unless they are saved this way.

- **Copy path** puts the entity's path on the clipboard: its name and its parents' names from the
  root down, joined by `/` (a `/` inside a name is written `\/`; an unnamed entity is `Entity <id>`).
- **Save branch as prefab** reads the entity and its children (at most 256, parents first) and writes
  them as a new `.prefab.ron` under `assets/prefabs/` (numbered when the name is taken) through the
  same writer as **Create prefab**, with its `.meta` and a library entry. The branch root's
  `Transform` becomes the identity so the prefab places where its instance goes. Derived and identity
  components (`GlobalTransform`, hierarchy links, guids, level membership, `Name`) are not copied; a
  component the editor does not know, the runtime did not serialize, or whose value does not fit the
  editor's type is left out and listed in `skipped`.

Saving writes a file and changes nothing in the edit world, so it adds no undo step; the file stays
after the game stops.

## `editor.remote_copy_path`

Read-only. Params: `entity` (the runtime entity id). Returns `{ entity, path }`. The tree is read
again once when the entity is not listed yet.

## `editor.remote_save_prefab`

Mutating, permission `edit_scene`. Params: `entity` (the branch root), `path` (a new project path
under `assets/` ending in `.prefab.ron`; default `assets/prefabs/<name>.prefab.ron`). Returns
`{ entity, path, asset, entities, skipped: [{ entity, component, reason }], truncated }`.

```json
{ "entity": 4294967301, "path": "assets/prefabs/cart.prefab.ron",
  "asset": "6f9c1a2e-0000-4000-8000-00000000c0de", "entities": 2,
  "skipped": [{ "entity": 4294967302, "component": "Gear", "reason": "not registered in the editor" }],
  "truncated": false }
```

## Pick and free camera in a Game tab

A separate-process Game tab (a PIE server or client shown in the editor) has two toggles in its
toolbar:

- **Pick**: a click on the picture selects what is under the cursor in that game. The remote world
  switches to the process and selects the row. The game's own picking answers: its GPU picking
  buffer (`seeing.pick_entity`) first, which finds what is drawn on top, flat sprites included, then
  the camera ray (`camera.raycast`) over meshes, cast again past each hit to list what lies behind,
  nearest first, at most 8. Entities locked in the edit world (the Outliner's lock or a locked layer)
  are matched to the game's entities by path and skipped. One hit is selected at once; several open
  a list to choose from (Esc or **Cancel** closes it). Ctrl+click toggles the hit into the selection.
- **Free camera**: spawns an editor camera named "Editor free camera" in the game. It copies the game
  camera's `Camera` with an order 10000 higher, so it draws over the game camera, and starts where the
  game camera looks from. With the picture focused, W A S D move it, Q E move it down and up, a right
  drag turns it and the wheel sets its speed. Turning it off despawns it.

While either toggle is on, the game gets no input from the tab. Neither tool edits the edit world, so
neither adds an undo step.

## `editor.game_pick`

Read-only (it changes only what the remote panels show). Params: `process` (`server` or
`client <k>`, as `editor.pie_processes` lists them), `u` and `v` (the point on the game's image,
0..=1 from the top left), `add` (toggle the hit into the selection), `choose` (which hit to select,
default 0, the nearest), `width` and `height` (the image size in pixels; with them the picking
buffer is read too). Returns `{ process, source, hits: [{ entity, name, distance, via }],
skipped_locked, selected }`; `via` is `buffer` or `ray`, and `distance` is null for the buffer's hit.

```json
{ "process": "server", "source": "pie-server",
  "hits": [{ "entity": 4294967310, "name": "Barrel", "distance": 4.2, "via": "ray" },
           { "entity": 4294967311, "name": "Floor", "distance": 6.0, "via": "ray" }],
  "skipped_locked": 1, "selected": [4294967310] }
```

## `editor.game_free_camera`

Mutating, permission `play`. Params: `process`, `on` (turn the free camera on or off; omitted:
leave it), `move` (`{ forward, right, up }` each -1..=1, `{ yaw, pitch }` in radians, `dt` seconds,
default 1), `speed` (meters per second, 0.1..=500, default 5). An assistant needs the `drive` seat.
Returns `{ process, on, entity, game_camera, eye, yaw, pitch, speed }`.

```json
{ "process": "client 0", "on": true, "entity": 4294968296, "game_camera": 4294967346,
  "eye": [0.0, 2.0, 0.0], "yaw": 0.0, "pitch": 0.0, "speed": 5.0 }
```

## Error codes

| Code | When |
|---|---|
| `remote_no_source` | The named source is not listed by `editor.remote_sources`. |
| `remote_not_connected` | The runtime could not be reached: no endpoint in its agent directory yet, the connection was refused or dropped, or a call timed out. |
| `remote_call_failed` | The runtime refused a call (its own error is in the message). |
| `remote_no_selection` | `editor.remote_set` (or `editor.remote_select { entities }`) without a runtime selected, with nothing selected there, or with no selected entity having the component. |
| `remote_bad_path` | `path` names no field of the component's value. |
| `live_link_no_session` | `editor.live_link { on: true }` with no play session and no runtime selected. |
| `remote_branch_not_listed` | `editor.remote_copy_path` or `editor.remote_save_prefab` names an entity the running game does not list. |
| `game_pick_bad_process` | `process` is not `server` or `client <k>`. |
| `game_pick_no_process` | No running PIE process of that role with an agent connection. |
| `game_pick_bad_point` | `u` or `v` is missing or outside 0..=1. |
| `game_pick_bad_choice` | `choose` names no hit. |
| `free_camera_no_camera` | The game has no camera to copy, or its `Camera` is not reflected. |
| `free_camera_off` | `editor.game_free_camera { move }` while the free camera is off. |
| `free_camera_bad_move` | `move` or `speed` is malformed or out of range. |
| `seat_staging_unsupported` | An assistant without the `drive` seat calls `editor.remote_set` or `editor.game_free_camera`: an edit of a running game cannot be proposed. |

## Known limits

- A device game is listed only for the editor's own Android launch of a dev build with the agent
  feature (`editor.launch { target: "android" }`, ADR-8472); a game started some other way is attached
  with `regia install-android --attach` and `attach`.
- An enum field is a choice of its variants. The editor takes them from the runtime's `types.describe` schema
  (asked once per component type per connection, at most 16 types per read), else, for the unit variants, from
  its own registry, so a game type the editor never loaded is a choice too. Switching to a variant that carries
  data writes it with its fields at the schema's defaults, in the same `scene.apply_edits` transaction as any
  edit; then edit the fields. A schema entry that is neither a `const` nor a one-field object is not offered:
  write such a value with `editor.remote_set` (ADR-13129).
- A text field whose type carries an asset filter (`@AssetFilter`; `types.describe` reports it as `x-asset-filter` on
  the field's schema) has a search button next to it that lists the project's matching assets; the value is still
  the project-relative path. A field the runtime does not describe, or whose type has no filter, stays plain text.
- The live link mirrors the parent of a spawned entity and a later move of an existing entity (`reparent`).
- Pick matches locked entities by path, so two siblings with the same name are both skipped when one
  is locked. A game without the GPU picking buffer is picked by ray only (flat sprites without a
  collider are not found).
- The free camera lives in the running game: it ends with the process, and a game that despawns
  cameras may remove it.

## Testing it

`crates/regia_editor/src/remote_world.rs` starts a headless runtime for its tests: a scene world
served by a real loopback agent server on its own thread, advertised in a unique agent directory, the
way a launched game is. The tests list it with `editor.remote_sources`, select it, check that the
remote Outliner draws its entities as accessible rows, set a field with `editor.remote_set` and read
the value back through the protocol and from the runtime's own world, and reach a remote row from
the keyboard. `crates/regia_editor/src/live_link.rs` starts a real play session and checks that a
gizmo drag (`SetTransform`) in the edit world moves the play entity with the same guid, that edits
reach a launched runtime by guid, and the spawn, delete and conflict cases.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.live_link
editor.remote_select
editor.remote_set {"component": "<component>", "value": "<value>"}
editor.remote_sources
editor.game_free_camera {"process": "<process>"}
editor.game_pick {"process": "<process>", "u": 1.0, "v": 1.0}
editor.remote_copy_path {"entity": 1}
editor.remote_save_prefab {"entity": 1}
```
