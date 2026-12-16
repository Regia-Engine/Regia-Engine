# Logic graph drops and wires (agents)

The Logic Graph panel ([Logic graphs](logic-graph.md)) takes entities and assets dropped on its canvas, shows
whether a wire will connect while it is being dragged, and has two pin modifiers: break every wire on a pin, and
pick up a wire to move it. Every edit is one undo step. Nothing here changes the `.logic.ron` format: an entity
reference is an ordinary action node (ADR-14363).

## Entity references: `scene.resolve_entity`

`regia_ai::logic::RESOLVE_ENTITY_TASK` (`"scene.resolve_entity"`) is an engine task an action can name. It has
two bindings:

| Binding | Type | Meaning |
|---|---|---|
| `guid` | string literal | The stable scene GUID of the entity (`EntityGuid`), as `67e55044-10b1-426f-9247-bb680e5fe0c8`. |
| `into` | string literal | The blackboard key that receives the entity. |

Each time the action runs it looks the GUID up again (nothing is cached): when an entity carries it, the task
writes `BbValue::Entity` to `into` and succeeds. When no entity carries it, the task removes `into` and fails, and
the log gets one warning per graph instance and GUID. An entity despawned after it was resolved is handled the
way every entity key is: actions that target it see a dead entity and fail.

## In the editor

- **Drop an entity** from the Outliner on the empty canvas: the panel adds a `scene.resolve_entity` action at the
  drop point with `guid` filled in and the entity's display name as its title. `into` names an entity key: the key
  already bound to that GUID if the graph has one, else a new key named after the entity (`door`, `door_2`, … while
  the name is taken). An entity without an `EntityGuid` is refused.
- **Drop an asset** from the Content Browser on an action: the action's matching asset field is set (a `.seq.ron`
  fills `sequence`, a `.cue.ron` fills `cue`). On the empty canvas the panel adds the action that plays it
  (`logic::PlaySequence`, `logic::PlayCue`).
- A `scene.resolve_entity` node whose GUID matches no entity in the edited scene shows a warning badge.
- **While a wire is dragged** every pin it may connect to is ringed in the theme's signal color. Hovering a pin it
  may not connect to rings it in the error color and shows why before release:

  | Reason | When |
  |---|---|
  | `wrong_direction` | The target is the same kind of pin (output to output, input to input). |
  | `same_node` | The target is on the node the wire leaves. |
  | `type_mismatch` | The pins carry different kinds (flow, guard, data). |
  | `cycle` | The wire would close a loop. |
  | `pin_busy` | The target only takes one wire and has one. |
  | `read_only` | The graph cannot be edited (a material instance). |

- **Alt + click** a pin to break every wire on it (one undo step). Right-click on a pin does the same.
- **Ctrl + drag** from a wired pin picks its wires up: release on a pin to reconnect them there (the old wires go
  and the new ones come in one undo step), or on the empty canvas to leave them disconnected.

The same feedback and modifiers work on the animation blend-tree, procedural and material graph canvases (the
animation state machine has neither). The procedural canvas also refuses a kind mismatch, and the procedural and
material canvases refuse a cycle at release. On the material canvas a wire moved off an input pin is two undo steps
(pick up, then connect).

## `editor.logic_drop`

| Param | Type | Notes |
|---|---|---|
| `entity` | number | An edit-world entity (its bits, as `scene.query` returns). |
| `guid` | string | An entity's stable scene GUID; works even when no entity carries it yet. |
| `asset` | string | A project asset path. |
| `node` | number | The action an asset is dropped on. Leave it out to add a new action. |
| `at` | array | `[x, y]` canvas position of a new node (default `[0, 0]`). |

Give exactly one of `entity`, `guid` and `asset`. Result: `{ revision, created, key, param }`: `created` lists the
new node ids, `key` is the entity key an entity drop writes, `param` the asset field filled.

```json
{"jsonrpc":"2.0","id":1,"method":"editor.logic_drop","params":{"guid":"67e55044-10b1-426f-9247-bb680e5fe0c8","at":[40,80]}}
```

## `editor.logic_connect_check`

| Param | Type | Notes |
|---|---|---|
| `from` | number | The node the wire leaves (its out pin). |
| `to` | number | The node the wire enters (its in pin). |

Result: `{ allowed, reason, message }`. `reason` is one of the table above (`same_node`, `type_mismatch`,
`cycle`, `pin_busy`) or `null` when `allowed` is `true`. The graph does not change.

```json
{"jsonrpc":"2.0","id":2,"method":"editor.logic_connect_check","params":{"from":1,"to":3}}
```

## `editor.logic_break_pin`

| Param | Type | Notes |
|---|---|---|
| `node` | number | The node. |
| `side` | string | `in` or `out`. |

Result: `{ revision, removed }`, `removed` being the `[from, to]` wires broken (empty when the pin had none; no
undo step is added then). To move a wire, send one `editor.logic_edit` with a `disconnect` and a `connect` op.

```json
{"jsonrpc":"2.0","id":3,"method":"editor.logic_break_pin","params":{"node":3,"side":"in"}}
```

## Errors

All three methods answer `F0002` with `data.reason`:

| Reason | When |
|---|---|
| `no_graph_open` | No graph is open (`editor.logic_open` first). |
| `missing_param` | `from`, `to` or `node` is missing. |
| `bad_params` | Not exactly one of `entity` / `guid` / `asset`; `at` is not `[x, y]`; `side` is not `in` / `out`. |
| `unknown_node` | A node id is not in the graph. |
| `no_entity` | `entity` is not a live entity. |
| `no_guid` | The entity has no `EntityGuid`. |
| `bad_guid` | `guid` is not a GUID. |
| `not_an_asset_target` | An entity was dropped with `node` set (entities drop on the empty canvas). |
| `no_asset_field` | `node` is not an action, or its task takes no parameter for that asset kind. |
| `unsupported_asset` | No logic action plays the asset. |
