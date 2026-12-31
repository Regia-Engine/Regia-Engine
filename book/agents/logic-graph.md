# Logic graphs (agents)

A **logic graph** is a designer-facing list of *when event E happens, if condition C holds, run
actions A1, A2, …* rules. It is authored as a `.logic.ron` file (format:
[`docs/formats/logic-ron.md`](../../docs/formats/logic-ron.md)), compiled into a small rule
interpreter (`regia_ai::logic::LogicGraph`) and ticked once per fixed step on the entity that holds
it. "Logic Graph" is the working name (spec 102, project decision 1 is open). This page is the phase-1
reference: the runtime and the six `logic.*` methods (`logic.debug` and `step` are phase 4); [Editor canvas](#editor-canvas-phase-2) covers
the phase-2 Logic Graph panel and its five `editor.logic_*` methods; [Integrations](#integrations-phase-3)
covers phase 3: world blackboards (`logic.world`, `logic.world_set`), the sequence, input and net event
arms and the sequencer, cue and Lua actions. [Performance](#performance-phase-4) covers the
allocation-free steady state of phase 4.

## Runtime in one paragraph

One entity holds at most one `LogicGraph`, usually with a `Blackboard` (the *entity* scope) and a
`LogicInbox` (named events waiting for the next tick). Each fixed step, after behavior trees and
state trees, the graph runs: a paused graph does nothing; the first tick after a start queues
`Start`; due `Timer` arms are queued (arm order, then period); every watched key written since the
last tick queues one `BlackboardChanged` event (key order); then the inbox, oldest first (at most 64
a tick: the oldest overflow is dropped with an `inbox_overflow` trace line). While nothing drains an inbox (the graph
is paused, the entity is disabled, parked by a layer or has no graph) it keeps the newest 64 events with their payloads. Suspended action chains
resume first, then each event runs the rules in priority order (higher first, ties in declaration
order). Events emitted during a tick (by `logic::EmitEvent`, `logic.emit` or gameplay code) arrive on
the **next** tick, so two rules that emit each other's events advance one hop per tick.

## Scopes

| Key | Store |
|---|---|
| `local/x` | the graph's locals (declared with defaults in `locals:`) |
| `entity/x` or `x` | the entity's `Blackboard` |
| `world/<name>/x` | the world blackboard `<name>` (`LogicWorldBlackboards`), shared by every graph that declares `<name>` in its `world:` list |
| `event/x` | the payload of the event the rule fired on, read-only: `event/other` (the other party, an entity), `event/amount`, `event/name` (the event's name), `event/value` |

The `event/` scope is filled for each firing from the payload the sender attached
(`LogicInbox::push_with`, `LogicGraph::send_event_with`, both taking a `LogicEventPayload`); a key the
payload does not carry reads as unset. A rule's chain copies the board when it starts, so an action
that runs over several ticks keeps reading the event that started it. Only the four keys exist
(`event/other` … `event/value`; anything else is `unknown_scope`); `logic::SetBlackboard` on an `event/`
key and a `BlackboardChanged` watch of one are `bad_value`. Actions act on the graph's own entity when
`target` is unset; `{ "BbRef": "event/other" }` names the event's other party instead, for example the
unit a match-rules event scored for.

A key with any other `/` prefix, or a `world/` key whose board the graph does not declare, is
`unknown_scope`. There is no shadowing: `local/x` and `x` are two stores.

## Built-in actions

| Task | `set` parameters |
|---|---|
| `logic::SetBlackboard` | `key` (a scoped key string, literal or `BbRef`), `op` = `set` (default) / `increment` / `append`, `value` (required for `set` and `append`; `increment` adds 1 without it). An `append` past 64 KiB fails: `action_failed` in the trace, the key unchanged |
| `logic::EmitEvent` | `event` (string), `target` (optional `BbRef` to an entity value; default: this graph) |
| `logic::EnableEntity` / `logic::DisableEntity` | `target` (optional `BbRef` to an entity value; default: this entity). Removes or inserts the ECS `Disabled` marker. |

Any task registered in the `BtTaskRegistry` is also an action: its `set` bindings are written into the
entity blackboard before each tick, it ticks once per fixed step, `Running` suspends the chain until
the next tick, `Failure` stops the chain (`action_failed`). A rule fires again only when its chain has
finished (`chain_busy` otherwise). On a peer where `LogicAuthority` says no, the graph still ticks but
skips its sim actions: every built-in and every task not marked presentation
(`BtTaskRegistry::mark_presentation`; `logic::PlaySequence` and `logic::PlayCue` are).

## Methods

All errors are `F0002` with `data.reason` unless noted. Unknown or missing parameters: `missing_param`.
The guide topic `logic-graphs` (`agent.guide { "topic": "logic-graphs" }`) summarizes them.

### `logic.compile { text | path }`

Parses and compiles without building an entity. Never mutates the world.
Result: `{ ok, rules: [name in evaluation order], errors: [{ reason, rule?, detail }] }`. A compile
problem is *not* a protocol error: `ok` is false and `errors[0].reason` says why.

### `logic.control { entity, op }`

`op` is `pause`, `resume`, `restart` or `step`. Result: `{ status: "running" | "paused" | "not_started", paused }`.
`restart` resets cooldowns, timers, locals and suspended chains; the next tick runs the `Start` rules.
`step` runs exactly one more tick (inbox events that waited during the pause included) and pauses
again; on a running graph it pauses at the end of the next tick.

### `logic.emit { entity, event }`

Appends `event` to the entity's `LogicInbox` (created if absent). Result: `{ queued }` (events now
waiting). The graph sees it on its next tick; an `EntityEvent(event)` rule matches it.

### `logic.reload { entity, text | path }`

Compiles the new definition and hot-swaps it. Result: `{ outcome: "kept" | "restarted" }`. Kept: the
tick count, locals by name (new ones take their default, removed ones vanish), fire counts, cooldowns,
timer schedules and suspended chains of rules that kept their name (and task list), and the inbox.
Restarted: a `Start` rule that did not exist before must run, or a suspended chain's rule was removed
or now runs other tasks; locals, fire counts and the inbox still carry. A definition that does not
compile is refused with its compile reason and the running graph is untouched. Each call adds a
record to the `LogicReloads` log (Rust hosts can also queue a compiled graph there; it swaps in at
the start of the entity's next tick).

### `logic.status { entity }`

The `LogicGraphStatus`: `{ running, paused, ticks, evaluations, rules: [{ name, fires, matches,
last_fired_tick, cooldown_remaining, chain_busy }], locals: { name: value }, world: { "<board>/<key>":
value }, trace: [line] }` (`world` holds the graph's declared boards, at most 64 entries). With
`scopes: true` the answer adds `scopes: { world, locals, entity, boards }`: the declared board names,
every local, the entity's `Blackboard` and the declared boards' values, uncapped (a debugger's paused
snapshot; values are bool, number, string, `[x, y, z]` or `{ "entity": bits }`). The
same component is reflected, so `play.wait_until` can wait on it:

```json
{ "method": "play.wait_until", "params": { "condition": {
  "entity": 4294967301, "component": "LogicGraphStatus", "path": "rules[0].fires", "op": "gte", "value": 1 } } }
```

Trace lines read `tick N: <kind> <detail>` with kinds `event_received`, `rule_matched`,
`rule_rejected`, `action_started`, `action_failed`, `chain_busy`, `reload_kept`, `reload_restarted`,
`inbox_overflow` and `breakpoint` (`breakpoint rule <name>`, `breakpoint event <name>`; at most 64
lines, oldest first). An event no rule listens for is traced as
`event_received <name> (dropped: no rule)`.

### `logic.list { defs? }`

Every entity with a `LogicGraph`, in id order: `{ graphs: [{ entity, fingerprint, rules, running,
paused, ticks, source, debug: { pause_on_rule, pause_on_event, disabled }, def? }] }`. `fingerprint`
is `LogicGraphDef::fingerprint` as 16 hex digits (equal definitions share it, so a debugger finds the
graphs that run an open file without reading their text), `source` the project file a
`LogicGraphRef` names (or null), `debug` the `logic.debug` lists, `def` (with `defs: true`) the
definition as RON text.

### `logic.debug { entity, pause_on_rule?, pause_on_event?, disabled? }`

Breakpoints and disabled rules (spec 102 § 9 and § 13 P4), held in the entity's `LogicGraphDebug`
component (reflected, never saved in the asset; compiled into every build profile, release included,
ADR-13195): a fire of a rule
named in `pause_on_rule`, or an inbox event named in `pause_on_event` (only `EntityEvent` inbox
events, never a timer, watch or start), pauses the graph **at the end of that tick** (the rest of the
tick still runs) and traces `breakpoint rule <name>` / `breakpoint event <name>`. Rules named in
`disabled` never match (no evaluation, no trace line). Omitted lists keep their value; an empty list
clears one. Result: `{ pause_on_rule, pause_on_event, disabled }`. Advance with `logic.control step`,
continue with `resume`. A graph without the component costs nothing extra per tick.

## Error reasons

| Reason | Methods | Meaning |
|---|---|---|
| `missing_param` | all | a required parameter is absent (`text`/`path`, `entity`, `op`, `event`); also a built-in action missing a required `set` key (compile) |
| `entity_not_found` | control, emit, reload, status | the entity id is not a live entity |
| `no_logic_graph` | control, emit, reload, status | the entity has no `LogicGraph` |
| `bad_op` | control; compile | `op` is not pause/resume/restart/step; a `logic::SetBlackboard` op is not set/increment/append |
| `bad_value` | emit, world_set; compile | an empty event; an empty rule, local or key name, a non-finite number, a zero timer period, more than 64 locals, 16 world boards or 32 `set` entries, a world board name that is empty or holds `/`, an empty sequence/marker/message/action name in an event arm, a built-in parameter of the wrong type; `logic.world_set`: a bad board or key, or a value that is not a bool, number, string, `[x, y, z]` or `{ "entity": bits }` |
| `parse` | compile, reload | the RON text does not parse |
| `unsupported_version` | compile, reload | `format_version` is not 1 |
| `too_many_rules` | compile, reload | more than 256 rules |
| `too_many_actions` | compile, reload | a rule has more than 16 actions |
| `condition_too_deep` | compile, reload | a condition nests deeper than 16 |
| `duplicate_name` | compile, reload | two rules, two locals or two world boards share a name |
| `unknown_task` | compile, reload | an action names neither a built-in nor a registered task |
| `unknown_scope` | compile, reload | a key's prefix is not `local/`, `entity/`, `world/<declared board>/` or none |
| `unsupported_feature` | compile, reload | not raised since phase 3 (it named the then-unbuilt world list and sequence, net and input arms); kept so clients that match on it still parse |
| `board_not_found` | world | no world blackboard has that name (a graph creates its declared boards on its first tick) |
| `rule_not_found` | debug | a name in `pause_on_rule` or `disabled` is not a rule of the graph |
| `dev_only` | debug | no longer raised: `logic.debug` is in every build profile (ADR-13195); kept so clients that match on it still parse |

`dangling_wire` is an editor issue code (below). `missing_param`, `entity_not_found`, `no_logic_graph`
and `bad_value` (a list that is not an array of names, an empty event name) apply to `logic.debug` too.

## Integrations (phase 3)

Spec 102 § 13 P3, ADR-7268. World blackboards and the event arms are in `regia_ai`; the actions and
routes that need the sequencer, audio, Lua or the net layer are in the umbrella crate:
`regia::logic_bridge` (Cargo feature `logic`), installed with `LogicBridgePlugin` next to `AiPlugin`.

### World blackboards

A graph lists the boards it uses in `world: ["gatehouse"]` and reads or writes `world/gatehouse/<key>`
in conditions, `BbRef`s, `logic::SetBlackboard` keys and `BlackboardChanged` watches. Boards live in
the `LogicWorldBlackboards` resource (one `Blackboard` per name) for as long as the world; a graph
creates its declared boards on its first tick. Writes are counted like entity writes, so one graph's
`SetBlackboard` wakes another graph's `BlackboardChanged(key: "world/gatehouse/alarm")` on its next
tick. At most 16 boards per graph; names are non-empty, without `/`, unique.

### `logic.world { board? }`

Reads the boards: `{ boards: { "<board>": { "<key>": value } } }`, every board or only `board`
(`board_not_found` when it does not exist). Read-only.

### `logic.world_set { board, key, value }`

Writes one value (a bool, number, string, `[x, y, z]` or `{ "entity": bits }`) into a board, creating
the board when missing. Result: `{ board, key, value, writes }` (`writes` is the key's write counter).
Graphs watching the key see the write on their next tick. Reasons: `missing_param`, `bad_value`.

### Event arms

The three arms arrive through the inbox under fixed spellings, so `logic.emit` can raise any of them
by hand when testing a graph:

| Arm | Inbox event | Raised by |
|---|---|---|
| `OnSequenceMarker(sequence, marker)` | `sequence_marker:<sequence>#<marker>` | a sequence player with a `LogicSequenceSource` (every `logic::PlaySequence` player has one) crossing the marker; the graph that started it and every bound target with a logic graph hear it |
| `InputAction(action)` | `input_action:<action>` | the bound action's press edge (one fixed step) on the entity a `PlayerController` possesses, for that controller's player, and on every entity marked `LogicInputListener { player_index }` for that player (a level, HUD or menu graph; ADR-10294); an entity both possessed and listening hears one event per press |
| `OnNetMessage(message)` | `net_message:<message id>` | a net message applied at `NetSet::Apply` whose target has a logic graph, for message types routed with `app.add_logic_net_message::<M>()`; the sender's tick is written to the target's `net_message_tick` first; order = application order |

### Actions

| Task | `set` parameters | Kind |
|---|---|---|
| `logic::PlaySequence` | `sequence` (a `SequenceLibrary` name, usually the `.seq.ron` path), `target` (optional entity; default this entity), `bind` (optional binding name; default `target`) | presentation (`client`) |
| `logic::StopSequence` | `sequence` (optional; without it every sequence this graph started) | presentation (`client`) |
| `logic::PlayCue` | `cue` (a registered cue name, or a `.cue.ron` path whose file stem is the name), `target` (optional entity: the cue follows its emitter), `at` (optional `Vec3` `BbRef`: plays there) | presentation (`client`) |
| `logic::CallLua` | `mod`, `function`; every other entry reaches the function as a table | sim (`lua`) |

`PlaySequence` spawns one player and succeeds at once; an unknown sequence fails the action. A
re-fire with the same sequence, binding and target restarts the player it started before (from the
library's current sequence) instead of spawning another, so a rule that fires again and again keeps
one player per target and its markers come back once per play (ADR-10294). `StopSequence` stops the
players this graph started and despawns them (bound values are restored as for any stopped player); a
player a host started and tagged with `LogicSequenceSource` is stopped, not despawned; nothing to stop
still succeeds, a `sequence` that is not a non-empty string fails the action.
`PlayCue` plays through `Audio::play_cue` (a play refused by the cue's cooldown still succeeds; an
unknown cue fails the action); with `target` through `Audio::play_cue_on` with the target's
`AudioEmitter` (or the default one), so the voice shows on that emitter in `audio.list_emitters`; with
`at` through `Audio::play_cue_at`. A `target` that is not a live entity, or an `at` that is not a
`Vec3`, fails the action. `CallLua` runs inside the mod's budget and memory cap: `false` fails the
action, any other return succeeds, and a Lua error fails only the action — the mod stays enabled and
the graph keeps running. From Lua, `regia.emit(name, value, target)` (spec 84 as amended) raises
`name` in the target entity's graph inbox; without a target it goes to every entity marked
`LogicModHost { mod_id }` for that mod. Events no graph takes stay in `LogicLuaUnrouted`.

**Payload drop (intended, v1; ADR-7268 addendum).** Only the event *name* crosses into the inbox:
the inbox stays plain strings (spec 102 § 4.1), the route writes no blackboard key (contrast the net
arm's `net_message_tick`), and the emitted `value` does not reach the graph. To hand a value to a
graph, keep it in the mod's Lua state (the source of truth) and read it from the game side with
`LuaMods::call_function` (it returns the value) or, for events no graph took, from
`LogicLuaUnrouted` (unrouted events keep their full value), then write it into the entity or world
blackboard that graph conditions read. A graph can also call back into the mod with `logic::CallLua`,
whose `set` map reaches the function as a table. A blackboard payload convention for Lua-routed
events (the route writing the value, as the net arm does with the tick) is a v2 candidate needing its
own ADR, not implemented here.

### Palette (editor)

The Logic Graph palette lists the `Sequence marker`, `Input action` and `Net message` arms under
Events and `logic::PlaySequence`, `logic::StopSequence` and `logic::PlayCue` under Actions, each
action with its starting `set` entry (`sequence` / `cue`, from `regia_ai::logic::INTEGRATION_ACTIONS`),
whether or not the editor's task registry has the bridge loaded. `editor.logic_palette_search` finds
them (`"sequence marker"`, `"play cue"`, `"input action"`, `"net message"`) and each hit's `ops` add
the node in one undo step.

### Networking

With the `net` feature `LogicBridgePlugin` installs a `LogicAuthority` built on `NetRole`: an entity
without a role, or with `Authority` / `Local`, runs everything; on `Proxy` and `Predicted` copies the
graph still ticks and runs only presentation actions.

## Determinism

Timers count fixed steps (a graph the AI tick budget defers is woken on the step its timer is due),
jitter comes from the graph `seed` through SplitMix64, rules run in a fixed order and every map is a
`BTreeMap`. The same definition, seed, writes and events give a byte-identical `LogicGraphStatus`.

## Performance (phase 4)

A steady graph allocates nothing per tick, including ticks that fire rules, write the `local/`,
entity and `world/` scopes, take inbox events and trace (spec 102 § 13 P4.3, ADR-7282): the trace is
a ring of typed records formatted only when read, and `LogicGraphStatus` is refreshed in place (only
new trace lines are formatted, into the buffers of the lines that dropped out). `logic.status` and the
editor's live view print the same trace text as before. `logic::EmitEvent` reuses the buffers of
inbox events the graph consumed. What still allocates: an emit from a graph that never receives
events, a `BbRef` key or event name, an action failure, the first write of a key, a reload.
`LogicGraph::write_trace_line` formats a line into a caller's buffer. The test is
`crates/regia_ai/tests/logic_graph_alloc.rs` (100 graphs × 25 compare rules, 1,000 steps); the
wall-clock microbenchmark in the same file is `#[ignore]`d and run by hand.

### Dogfood script (phase 4)

`crates/regia_editor/tests/logic_graph_dogfood.rs` (`cargo test -p regia_editor --test logic_graph_dogfood`, run
by the merge gate with the other editor tests) is the agent's whole session over the real dispatcher, in order:
`editor.asset_kinds` → `editor.create_asset { kind: "logic_graph" }` → `logic.compile { path }` →
`editor.open_asset` → `editor.logic_state { palette }` → `editor.logic_edit` (two rules; a refused `pin_type` wire;
an extra rule taken back by `editor.undo`) → `editor.logic_validate` → `editor.logic_save` → the saved file runs:
`logic.emit`, `play.wait_until` on `LogicGraphStatus`, `logic.status` → `logic.debug` breakpoint, `logic.control
step` / `resume`, a disabled rule → an edit saved and applied with `logic.reload { path }`
(`kept`, locals carried over) → `editor.open_asset` reopens the file clean. Copy it as a template for scripts of
your own.

## Editor canvas (phase 2)

The **Logic Graph** panel (`Panel::LogicGraph`, `regia_editor::logic_graph_editor`, ADR-7224) edits
a `.logic.ron` as nodes on an egui-snarl canvas: a rule is one **event** node (rule name, event arm,
priority, cooldown) wired through zero or more **condition** nodes into zero or more **action**
nodes, in execution order. Every node takes one wire in and gives one wire out, so a rule is a
chain. Pin types: an event has only an output; a condition feeds a condition or an action; an action
feeds the next action. Lowering to the file: no condition node is `Always`, one node is its
condition as written, two or more are `All` of them in wire order. A condition node's *mode*
(`leaf`, `all`, `any`, `not`) is the top of its condition tree; switching it re-wraps the same terms.
Opening a file raises it back into nodes (`All` of two or more terms becomes one node per term), so
re-saving an unchanged file writes the same bytes.

Positions are editor-only: they go to the `x.logic.layout.ron` sidecar next to `x.logic.ron`
(`format_version: 1, positions: { "<rule>#event" | "<rule>#condition<i>" | "<rule>#action<i>": (x, y) }`),
never into the frozen `.logic.ron`. A missing or broken sidecar gives the default three-column layout
(events left, conditions middle, actions right).

The panel's gestures (palette add, dropped-wire add-and-connect, wire drag, right-click a pin to
unwire, node menu delete, node drags, inspector fields) are the same `LogicOp`s the agent sends, each
gesture one step on the editor's undo stack (`editor.undo` reverts it; a node drag is one step).
While the game plays the panel lists the play world's graph entities, colors the watched graph's
rules by what they did on its newest traced tick (fired, matched, rejected, failed; an action node
lights up when its chain reached it) and shows its variables (`local/`, entity and `world/`),
with pause / resume / step buttons for the watched graph (breakpoints are set with `logic.debug`).
Saving during play reloads every graph that ran the file as last opened or saved through
`LogicReloads` (kept or restarted by rule name, spec 102 § 7); a graph running another file is never
touched. A graph a `LogicGraphRef` runs from the saved file reloads too, with that reference's local overrides kept
(a copy with overrides used to be missed), and a `.logic.ron` edited outside the editor reloads the running graphs
that name it when the asset watcher reports it (a file that does not compile is rejected and the graph keeps running).
In the Inspector the reference's `graph` field has an asset picker over the project's `.logic.ron` files.

### Creating and opening a graph file

Content ▸ **New ▸ Logic graph** and `editor.create_asset { "kind": "logic_graph", "path": "assets/…/x.logic.ron" }`
write the same file: an empty graph at format version 1 (no rules, locals or world boards), the bytes the panel
saves for an empty graph, which `logic.compile` and `LogicGraph::compile` accept. `editor.asset_kinds` lists the
kind in both tables: `create` (`logic_graph`, label `Logic graph`, extension `logic.ron`) and `open` (suffix
`.logic.ron`, panel `Logic Graph`, state `editor.logic_state` → `path`). A double click in the Content Browser, an
Output Log link and `editor.open_asset { path }` all open a `.logic.ron` through the one asset-open dispatcher
(`book/agents/content-browser.md`), which calls `editor.logic_open { path }` and brings the panel forward; the
answer's `reply` is `editor.logic_open`'s result, and `editor.logic_open`'s reasons come back unchanged. The
`.logic.layout.ron` sidecar is not an openable kind (`asset_kind_unknown`).

### `editor.logic_open { path? , create? }`

Opens a `.logic.ron` (and its sidecar) or, with `create: true`, starts an empty graph (saved to
`path` later). Returns `{ path, rules, nodes, valid, revision, discarded_unsaved }`.

### `editor.logic_state { palette?, ron? }`

The open graph: `nodes` (`id`, `kind`: `event | condition | action` with their fields, `pos`),
`wires` (`from`, `to`), `rules` (name, `event` node, `conditions`, `actions` in wire order), `locals`,
`next_id`, `valid`, `issues`, `selected`, the play-world `agents`, `watch`, `live` (`entity`,
`running`, `ticks`, `activity_tick`, `events`, `activity` per rule, `actions_started`, `fires`,
`locals`, `entity_vars`, `world_vars`, `matches_document`) and `reload` (`save`, `queued`, `kept`,
`restarted`, `rejected`, `reason`). Each rule also carries its `sentence`, the rule read as text with
task labels from the task docs (bold for the event and the actions, code for keys and values):

```json
"rules": [{ "name": "door", "event": 1, "conditions": [2], "actions": [3, 4],
  "sentence": "When **trigger_enter** and `entity/has_key`, then **Open door**, then **Play cue** `door_open`" }]
```

`palette: true` adds the event arms, condition kinds, modes and action `tasks`, the tasks by doc
category as `groups` (`[{ "category": "Audio", "tasks": [{ "task": "logic::PlayCue", "label": "Play cue" }] }]`,
categories in name order, the undocumented tasks last under `Other` with their path as label), each
documented task's `docs` entry (`category`, `label`, `summary`, `params`: `key`, `kind` = `int` /
`number` / `text` / `bool` / `entity` / `asset` / `key`, `default`, `help`, `asset_kind`;
`presentation`), and the `event_keys` of the `event/` scope; `ron: true` the text a save would write.

### Task docs

A task documents itself for the editor with `BtTaskRegistry::register_doc(path, TaskDoc)`:

```rust,wrap
# use regia_ai::state_tree::Literal;
# use regia_ai::{BtTaskRegistry, ParamDoc, ParamKind, TaskDoc};
# let mut registry = BtTaskRegistry::default();
registry.register_doc(
    "game::OpenDoor",
    TaskDoc::new("Doors", "Open door", "Swing a door open")
        .param(ParamDoc::new("speed", ParamKind::Number, "How fast it swings").with_default(Literal::Float(1.0)))
        .param(ParamDoc::new("target", ParamKind::Entity, "The door; empty means this entity")),
);
```

The palette groups actions by `category` and shows the `label`; the Inspector shows the `summary` and a
typed field per documented number, text and on/off parameter (entity, asset and key parameters use
the binding pickers). The engine's own tasks are documented in `regia_ai::logic::engine_task_docs`
and `BtTaskRegistry::doc` falls back to them. `cargo xtask book-check` fails when a task registered
under `logic::`, `kit::` or `rules::` has no doc or is named on no page under `book/agents/`.


### `editor.logic_edit { ops?, select?, watch?, control?, label? }`

One undoable edit: `ops` applied all or nothing (at most 1024). Returns `{ revision, created, valid,
issues, selected, watch }`; `created` lists the ids of added nodes. Ops (`"op"` names; enum fields use
the file's spelling):

```json
[
  { "op": "add_event", "rule": "open", "event": { "EntityEvent": "use" }, "priority": 0, "cooldown_ticks": 0, "id": 1, "at": [0, 0] },
  { "op": "add_condition", "condition": { "Key": "unlocked" }, "id": 2 },
  { "op": "add_action", "task": "logic::EmitEvent", "set": { "event": { "Literal": { "String": "opened" } } }, "id": 3 },
  { "op": "connect", "from": 1, "to": 2 },
  { "op": "connect", "from": 2, "to": 3 },
  { "op": "disconnect", "from": 2, "to": 3 },
  { "op": "move_node", "node": 3, "at": [480, 0] },
  { "op": "remove_node", "node": 3 },
  { "op": "set_event", "node": 1, "rule": "open_door", "event": "Start", "priority": 5, "cooldown_ticks": 60 },
  { "op": "set_condition", "node": 2, "condition": { "All": [{ "Has": "a" }, { "Key": "b" }] } },
  { "op": "set_condition_mode", "node": 2, "mode": "any" },
  { "op": "set_task", "node": 3, "task": "logic::SetBlackboard" },
  { "op": "set_binding", "node": 3, "key": "target", "value": { "BbRef": "door" } },
  { "op": "set_local", "name": "n", "default": { "Int": 0 } },
  { "op": "set_entity_var", "name": "hp", "default": { "Int": 100 } },
  { "op": "set_world_var", "board": "gatehouse", "name": "raised", "default": { "Int": 0 } },
  { "op": "set_graph", "description": "Gatehouse", "seed": 7, "world": ["gatehouse"] },
  { "op": "move_rule", "node": 1, "index": 0 },
  { "op": "set_action_param", "rule": "open", "action": 0, "key": "event", "value": { "String": "opened" } }
]
```

`set_action_param` sets a documented parameter of a rule's action by rule name and action index (in
wire order) to a literal of the parameter's kind; an op can also be sent in the single-key shape
`{ "set_action_param": { "rule": "collect", "action": 0, "key": "amount", "value": { "Int": 5 } } }`. A key the
task's doc does not list is `unknown_param`, a literal of the wrong kind `param_type` (an entity
parameter takes no literal: bind it with `set_binding` and a `BbRef` such as `event/other`).

`id` (add ops) picks the new node's id so later ops in the same batch can wire it; without it the
document's `next_id` is used. `set_binding`, `set_local`, `set_entity_var` and `set_world_var` without
`value` / `default` remove the entry. `set_entity_var` and `set_world_var` declare `.logic.ron` v2 typed
variables (ADR-8900): the default's kind is the type, and the runtime writes the default into the entity's
`Blackboard` or the world board when the graph starts and the key is missing. `select` (node id, 0 clears) and `watch` (play-world entity bits, 0 picks automatically) can be
sent with or without ops. `control` (`pause`, `resume` or `step`) acts on the watched play-world graph as the
live view's Pause, Resume and Step buttons do (applied at the next pump; not an undo step; ADR-7774).

### `editor.logic_attach { entity, event?, discard? }`

Gives a scene entity logic, as the Inspector's **+ Rule** button does on a component that raises
entity events: when the entity has no `LogicGraphRef`, writes an empty graph to
`assets/logic/<entity name>.logic.ron` (a free name: `_2`, `_3` … when taken) and adds a `LogicGraphRef`
to it (one undo step), then opens the entity's graph on the canvas. With `event`, also adds a rule on
`EntityEvent(event)` (a second undo step) named after the event. Returns
`{ entity, path, file, created, rule, discarded_unsaved }`; `created` is false when the entity already
had a graph, which is opened instead. Opening a different graph with unsaved edits is refused unless
`discard: true`.

```json
{ "method": "editor.logic_attach", "params": { "entity": 4294967301, "event": "trigger_enter" } }
→ { "entity": 4294967301, "path": "assets/logic/front_door.logic.ron", "created": true, "rule": "trigger_enter", "discarded_unsaved": false, "file": "/…/assets/logic/front_door.logic.ron" }
```

Components declare their events with `register_event_source(world, "<component type path>", &["trigger_enter", "trigger_exit"])`
(`regia_editor::logic_graph_editor::attach::LogicEventSources`); the **+ Rule** button offers the first.

### `editor.logic_save { path? }`

Writes the canonical `.logic.ron` and the layout sidecar atomically (`{ path, layout, valid, saves,
playing }`). A graph with errors is refused with `invalid_graph` (its `data.issues` lists them) and
nothing is written.

### `editor.logic_validate { text? | path? }`

Validates text, a file, or (with neither) the open graph without changing anything:
`{ valid, issues, rules }`.

### Issues

Each issue is `{ code, severity, node, rule, message }`; `node` points at the node to fix (the action
with the unknown task, the condition or action that names the bad key, else the rule's event node).
Each rule is checked on its own, so one bad rule does not hide another's problems.

| Code | Meaning |
|---|---|
| `dangling_wire` | a condition or action node is not wired to any event (the canvas only; a file has none) |
| `duplicate_name` | two rules (or two locals) share a name |
| `too_many_rules`, `too_many_actions`, `condition_too_deep` | past the § 3 limits (256 rules, 16 actions, depth 16) |
| `unknown_task` | an action's task is neither built-in nor registered (a **warning** when the editor has no task registry loaded and the project has no game crate; the integration actions `logic::PlaySequence`, `logic::StopSequence` and `logic::PlayCue` are known then, ADR-10294; with a game crate the binding catalog is checked and an unknown task is an **error**, ADR-13127) |
| `unknown_scope` | a key's prefix is not `local/`, `entity/` or none |
| `bad_value`, `bad_op`, `missing_param` | as for `logic.compile` (an empty rule name, a zero timer period, a built-in's parameters) |
| `unsupported_feature` | not raised since phase 3 (see the method reasons above) |

### Editor error reasons

| Reason | Methods | Meaning |
|---|---|---|
| `no_graph_open` | state, edit, save, validate (no args) | nothing is open: call `editor.logic_open` first |
| `missing_param` | open, edit, attach | `path` without `create`; `edit` with no `ops`, `select`, `watch` or `control`; `attach` without `entity` |
| `bad_control` | edit | `control` is not `pause`, `resume`, `step` or `step_to_fire` |
| `bad_path` | open, save, validate | the path does not end in `.logic.ron` (or no path to save to) |
| `path_outside_project` | open, save, validate | the path leaves the project, temp and working directories |
| `open_failed` | open | the file is not a readable version-1 `.logic.ron` |
| `bad_ops`, `too_many_ops` | edit | `ops` is not an array of known ops; more than 1024 |
| `unknown_node` | edit | an op (or `select`) names a node that does not exist |
| `duplicate_id` | edit | an add op's `id` is taken |
| `wrong_kind` | edit | e.g. `set_task` on a condition node |
| `pin_type` | edit | the wire breaks the pin types (into an event; action → condition; event → event) |
| `pin_busy` | edit | the output or input already has a wire (disconnect it first; the panel does that for a drag) |
| `cycle` | edit | the wire would close a loop |
| `no_wire` | edit | `disconnect` of a wire that does not exist |
| `bad_value` | edit, attach | a non-finite position, node id 0, an empty parameter name; an empty `event` |
| `unknown_rule`, `unknown_action` | edit | `set_action_param` names no rule, or an action index past the rule's chain |
| `unknown_param`, `param_type` | edit | `set_action_param` names a key the task's doc does not list, or a literal of the wrong kind |
| `logic_attach_no_entity` | attach | `entity` is not a live entity |
| `logic_attach_unsaved` | attach | another graph with unsaved edits is open; save it or pass `discard: true` |
| `logic_attach_io` | attach | the new graph file could not be written |
| `logic_attach_open_failed` | attach | the entity's graph file could not be opened |
| `invalid_graph` | save | the graph has errors; nothing was written |
| `save_failed` | save | the write failed |
| `bad_params` | validate | both `text` and `path` |
| `parse`, `unsupported_version` | validate | the text does not parse, or is not version 1 |

## Debugger and authoring helpers (ADR-8021)

The Logic Graph panel debugs a running graph in place: rule and event breakpoints with a
Breakpoints list, Step to the next fired rule, hover values on condition nodes, a Watch list with a
Live toggle, an evaluate box, wires that pulse when their rule fires, a Variables list, a fuzzy
palette search, and the open graph's issues in the editor-wide Problems panel. Every control calls
the same function as its method below. The runtime methods (`logic.debug`, `logic.control`) stay the
play-world API; these are the editor's.

**Step granularity.** A graph's tick evaluates every queued event against every rule and runs the
fired chains in one pass (`LogicGraph::tick`); it can stop only between ticks. So the finest step
past `step` (one tick) is **Step to the next fired rule**: `editor.logic_edit { control:
"step_to_fire" }` resumes the watched graph with a temporary breakpoint on every rule and pauses at
the end of the first tick in which any rule fires (the temporary entries leave
the debug lists once it paused).

**Breakpoints are per user.** They live in `<project>/.regia/logic_breakpoints.ron` (keyed by the
graph's project-relative path, `format_version: 1`), never in the `.logic.ron`, and apply in every
build profile, release included (they ride on `LogicGraphDebug`, ADR-13195). While the
game plays, the editor adds the open file's enabled breakpoints to the `LogicGraphDebug` of every
graph running that file and removes only what it added, so entries set with `logic.debug` stay.
**Debug-instance filter.** With two or more instances of the file running, the live view's instance
pick (`editor.logic_edit { watch }`) filters the debugger to that instance: the open file's
breakpoints go to its `LogicGraphDebug` only, and move with the pick (w13, ADR-8565). With no pick
(or a pick that left the world), they apply to every instance running the file, as above.

**Watch values come from a snapshot.** The editor copies the watched graph's scopes (its locals, its
entity's `Blackboard`, its declared world boards) when the graph pauses, or every editor frame with
Live on; a running graph with Live off costs nothing (`refreshes` counts the copies). Keys and
conditions resolve by the runtime's own scope rule (`regia_ai::logic::LogicScopeView`).

### `editor.logic_palette_search { query, from?, side?, limit? }`

Fuzzy search over the palette (events, conditions, actions), best first (ties in palette order).
With `from` (a node id) and `side` (`output`, the default, or `input`) only what a wire dragged from
that pin can connect to: an event's or a condition's output takes conditions and actions, an
action's output only actions; a condition's input is fed by events and conditions, an action's by
anything. Result `{ hits: [{ group, label, ops }], total }`: `ops` is the `editor.logic_edit` batch
that adds the entry (wired to `from` when given), at the origin.

### `editor.logic_variables {}`

`{ variables: [{ scope, name, type, default, uses }] }`: the locals (`local`, with `type` and
`default`), the declared world boards (`world`, `type` and `default` null), the typed world variables
(`world`, named `<board>/<key>`, with `type` and `default`; `.logic.ron` v2) and the entity keys: every
declared entity variable (with `type` and `default`) and every key the graph reads or writes without a
declaration (`type` and `default` null).

### `editor.logic_variable_set { scope, name, type?, default?, rename_to? }`

One undo step. `scope: "local"` declares the local or changes its `type` (`bool`, `int`, `float`,
`string`; the default converts) or `default` (a JSON bool, number or string); `scope: "entity"`
does the same for an entity variable (`.logic.ron` v2, ADR-8900: the runtime seeds the default when the
graph starts and the entity lacks the key); `scope: "world"` with a plain name declares a board, and
with `<board>/<key>` declares or retypes a world variable (declaring its board when missing).
`rename_to` renames a local, a board, a world variable's key (`<board>/<new key>`, same board) or an
entity key (and its declaration) and rewrites every reference (`BlackboardChanged` keys, condition
keys, `BbRef` bindings, `logic::SetBlackboard`'s literal key); a renamed local or entity variable keeps
its place, and a renamed board takes its world variables along. Result `{ revision, variables }`.

### `editor.logic_variable_remove { scope, name }`

Removes a local's, a board's, an entity variable's or a world variable's (`<board>/<key>`) declaration
(one undo step); references stay (a removed entity variable's key stays listed, untyped) and show as
issues where they no longer compile.

### `editor.logic_breakpoint_set { kind, name, enabled?, remove?, toggle? }`

`kind`: `rule` (pauses at the end of a tick the rule fires in) or `event` (pauses at the end of the
tick its inbox event arrives in; an arm that comes through the inbox: `EntityEvent`, sequence
markers, net messages, input actions). Without flags it adds the breakpoint enabled; `enabled:
false` disables it, `remove: true` removes it, `toggle: true` adds or removes it (F9). The graph
must be saved (breakpoints belong to its file). Result `{ exists, breakpoints }` (the list below).

### `editor.logic_breakpoint_list {}`

`{ graph, file, applies, rules: [{ name, enabled, node }], events: [{ name, enabled, node }], hits,
step_to_fire, error }`: `node` is the event node Go to selects, `hits` the breakpoints that paused the
watched graph on its newest tick (`rule <name>`, `event <name>`), `applies` true (breakpoints apply
in every build profile), `error` why the file could not be read.

### `editor.logic_watch { add?, remove?, add_condition?, remove_condition?, live? }`

Pins and unpins variables (`local/x`, `world/<board>/x`, `entity/x` or a bare entity key) and
condition nodes, and sets Live. Result `{ live, items: [{ label, key?, node?, value?, error? }],
snapshot: { entity, tick, paused } | null, refreshes }`; a value is the `Debug` text of the value
(`unset` when the scope holds none), a condition's is `true` or `false`.

### `editor.logic_evaluate { expression }`

While the watched graph is paused: evaluates a condition in the graph's own syntax (a `Condition` in
RON, as the inspector's Condition field takes it, e.g. `Compare(key: "local/n", op: Gt, value:
0.0)`) over the paused instance. `{ value, entity, tick }`.

### `editor.logic_debug_target { target?, dir? }`

Which game the debugger attaches to (ADR-13195). `target`: `auto` (the default: the play-in-editor
session while one runs, else a standalone game the editor launched), `play` (play-in-editor only) or
`launch` (the launched game only). A launched game, release builds included, is reached through its
own agent server (the per-launch directory the editor hands it in `REGIA_AGENT_DIR`), so
breakpoints, Step, Continue, Step to the next fired rule, the Watch list, the evaluate box, hover
values and wire pulses work on it as on play-in-editor. `dir` sets that directory by hand (a game
started outside the editor with its agent server on); an empty string clears it. The editor talks to
the game on its own thread, one round trip in flight at a time: the queued `logic.debug` writes and
`logic.control` op, then `logic.list` and the watched graph's `logic.status` (with `scopes` while it
is paused or Live is on). A lost connection is retried every 30 editor frames.

Result `{ target, dir, dir_override, attached, connected, error, answers, watched, graphs: [{ entity,
fingerprint, rules, running, paused, ticks, runs_open_file }] }`: `dir` the directory attached to
(null: not attached), `answers` the round trips answered so far, `watched` the graph entity the live
view shows, `runs_open_file` whether the graph runs the open file (its fingerprint equals the open
document's or its last save's). The panel's **Debug target** picker in the Live column sets
`target`.

### `editor.logic_hover { node, pin? | wire }`

What a pin or a wire carries on the watched graph: the text of the canvas tooltip a pin label or a
wire shows under the pointer (the tooltip shows while the game plays or is paused), and of the
**Pin values of #N** section the Live column shows for the selected node (the keyboard path: select
the node in the Nodes list, Tab to the section, Enter opens it). `pin` is `in` or `out` (default
`out`; an event node has only `out`); `wire: [from, to]` answers the source's out pin.

Result `{ node, pin, wire?, kind, rule, tick, flow, activity, fires, guard, guard_error?, bindings:
[{ name, value?, error? }], snapshot_tick, paused, lines }`:

| Key | Meaning |
|---|---|
| `kind` | `event`, `condition` or `action` |
| `rule` | the rule the node belongs to (null: no event reaches it) |
| `tick`, `activity` | the newest traced tick and what the rule did on it: `fired`, `matched` (held, but a cooldown or busy chain kept it from running), `rejected`, `failed`, or null (idle) |
| `flow` | whether the rule's flow passed the pin on `tick`: an event's out pin when the rule ran, a condition's pins up to the guard's verdict, an action's in pin once it started, an action's out pin once the next action started (null for the newest started action: the trace records starts, not ends) |
| `fires` | the rule's fires since the graph started |
| `guard`, `guard_error` | the guard up to the pin (the conditions before it; a condition's out pin includes itself) evaluated on the paused (or Live) scopes now, or why it cannot be |
| `bindings` | an action in pin's parameters as the task receives them now: a literal's value, a key binding's value read from the scopes (`<value> (from <key>)`) |
| `snapshot_tick`, `paused` | the scope copy `guard` and `bindings` come from |
| `lines` | the tooltip's lines |

With no play session or launched game the value is the node's rule and a line saying how to get one.

### `editor.logic_goto_node { node, path?, focus? }`

Brings the Logic Graph panel forward, selects the node and frames it: what a Problems row's link and
the Breakpoints list's Go to do. `editor.problems_panel` answers the open graph's issues as
`logic_graph: [{ path, node, severity, code, message }]` and the project's other logic graphs' as
`logic_project` (same row shape).

With `path` (absolute, or relative to the project; a row's `path` from `logic_project`) the method opens
that other `.logic.ron` first, then selects the node: the open graph with unsaved changes is never
replaced (`unsaved_changes`), a path that is no file is `open_failed`. Result `{ selected, focused, path? }`.

With `focus: true` the node's row of the **Nodes** list also gets the keyboard focus on the panel's next draw,
as Tab to that row does, so the canvas draws the focus ring (`canvas_keys::FOCUS_RING_WIDTH`, `focus_color`)
around the node (KI-ED-078, ADR-10939); `focused` says whether it did. A non-boolean `focus` is `bad_value`.
`editor.capture_panel { panel: "logic_graph" }` shows the ring and the selected node's inspector, for example
a condition node's fields (KI-ED-077; `crates/regia_editor/tests/logic_graph_panel_capture.rs`).

### Problems: the other logic graphs (KI-ED-076, ADR-10208)

The Problems panel lists the open graph's issues live (they follow its unsaved edits) under **Logic
graph**, and every other `.logic.ron` under the project under **Other logic graphs**: each file is
read and validated from disk (tasks checked against the task registry when the editor world has one,
as for the open graph). A file that does not read or parse is one `unreadable_graph` row. The scan
never runs per frame: when the Problems panel first draws, on its **Rerun** button and on every
`editor.problems_panel` call; a file whose bytes (and the task registry) are unchanged since the last
scan is not parsed again. A row's button opens that graph at the node.

### Screenshot

`editor.capture_panel { panel: "logic_graph" }` renders the panel (the open graph, with the selected node's inspector
and the Problems and Issues lists as drawn) offscreen on the GPU path as a PNG; `panel: "procgen_graph"` does the same
for the procedural graph panel.

### Keyboard

| Key or control | Does |
|---|---|
| F9 | toggles the breakpoint of the selected node's rule: the keymap command `logic.toggle_breakpoint` (graph scope, rebindable; acts while the Logic Graph panel's tab holds the keyboard focus or the pointer is over the panel, ADR-10217 (2); another focused panel keeps F9 otherwise, KI-ED-076) |
| The rule head's dot (a named button) | sets or removes the rule breakpoint |
| Search nodes (palette), Enter | adds the best match |
| A dropped wire's menu: type, Enter | adds the best match, wired |
| Breakpoints tab rows | enable box, Go to, Remove (Tab reaches each) |
| Variables tab fields, Enter | rename, set a default, declare a local or a board |
| Watch a variable, Enter | pins the key |
| Evaluate expression, Enter (while paused) | evaluates |
| A Problems row, Enter | opens the graph at the node |
| Inspector "Find usages of …", Enter | runs the search, shows the Usages tab |
| A Usages row, Enter | opens the graph at the node |
| **Nodes** list beside the canvas (Tab reaches it; a row per node, "go: Start (#1)") | Up / Down move between nodes; Enter selects the node and frames it on the canvas |
| Nodes row, Ctrl+Shift+C | starts a wire from the node's output (opens **Connect…**): type the target's row name, `#id` or a title only one node has, Enter completes it (the `connect` op, after freeing both pins), Escape cancels |
| Nodes row, Ctrl+Shift+A | opens the palette filtered to what the node's output feeds; Enter adds the first match wired after it |
| Nodes row, Alt+arrow / Delete | moves the node 16 units (Shift: 64; one undo step per press: `move_node`) / removes it (`remove_node`) |

The Nodes list is the canvas's keyboard route (FU-5, ADR-8628; `canvas_keys::graph_keys_ui`, the
material graph's pattern): each key makes the op `editor.logic_edit` takes, through the same
`edit` path, and `editor.logic_edit { select }` is Enter's selection. A wire target that names no
node (or a title two nodes share) is refused with a toast and changes nothing. The canvas is an
AccessKit `Canvas` node named "Logic graph canvas, N nodes". Test:
`cargo test -p regia_editor --lib logic_graph_editor::keys_tests`.

### Debugger error reasons

| Reason | Methods | Meaning |
|---|---|---|
| `no_graph_open` | every method here | nothing is open |
| `missing_param` | palette_search, variable_*, breakpoint_set, evaluate, goto_node, hover | a required parameter is missing (`hover`: neither `node` nor `wire`) |
| `unknown_node` | palette_search, goto_node | no such node |
| `bad_value` | palette_search, variable_set, breakpoint_set, watch, evaluate, hover, debug_target | `side`, `type`, `default`, `kind` or a name is not valid; an empty event name; `pin` is not `in` or `out`; `wire` is not `[from, to]`; `dir` is not a string |
| `bad_target` | debug_target | `target` is not `auto`, `play` or `launch` |
| `no_such_pin` | hover | the node does not exist, or has no such pin (an event's `in`) |
| `no_such_wire` | hover | the open graph has no wire `from → to` |
| `bad_scope` | variable_set, variable_remove | `scope` is not `local`, `world` or `entity` |
| `bad_name` | variable_set, variable_remove | a name is empty or has a `/` (a world variable is `<board>/<key>`, both non-empty; a rename keeps the board) |
| `duplicate_name` | variable_set | `rename_to` names an existing local, board, world variable or entity variable |
| `unknown_variable` | variable_set, variable_remove | no such local, board, world variable, used entity key or (remove) declared entity variable |
| `no_graph_path` | breakpoint_set | the graph was never saved |
| `rule_not_found` | breakpoint_set | the graph has no rule of that name |
| `not_found` | breakpoint_set | disable or remove a breakpoint that does not exist |
| `save_failed` | breakpoint_set | `.regia/logic_breakpoints.ron` could not be written, or it exists but could not be read (damaged, or a newer format version): it is kept as it is, never overwritten |
| `not_a_condition` | watch | `add_condition` names a node that is not a condition |
| `too_many_watches` | watch | the Watch list holds 64 entries |
| `not_paused` | evaluate | the watched graph is not paused (nothing to evaluate against) |
| `parse` | evaluate | the expression is not a `Condition` in RON |
| `unknown_scope` | evaluate | a key names a scope the graph does not declare (`world/<board>/` of an undeclared board) |
| `condition_too_deep` | evaluate | deeper than 16 levels |

## Find usages (w13, ADR-8565)

Which graphs use an event, a blackboard key or an animation parameter, across the project. A logic
node's context menu (right-click) has a **Find usages of event "x"** / **key "x"** / **param "x"**
item for each name the node uses, and the inspector shows the same buttons for the selected node
(the keyboard path: Tab to one, Enter). The answer fills the panel's **Usages** tab, one focusable row
per use; Enter or a click on a logic row opens that graph with the node selected and framed (a graph
with unsaved work is never replaced: save it first), on an animation-graph row opens it in its
editor. Code rows show the file and line.

The project index is built on demand (never per frame): every `.logic.ron`, `.animgraph.ron` and
`.rs` under the project root (hidden folders and `target` skipped, 50 000 entries at most). A file
whose content hash is unchanged since the last search keeps its extracted uses, so a second search
parses nothing.

| Kind | `how` | Where |
|---|---|---|
| event | `receives` | a rule's event arm, by its inbox name (`EntityEvent("x")` is `x`; `input_action:<a>`, `net_message:<m>`, `sequence_marker:<s>#<m>`) |
| event | `emits` | `logic::EmitEvent` with a literal `event`; in code a `.push("x")` on a line that names a logic inbox (`inbox.push("x")`, `entity.get_mut::<LogicInbox>()….events.push("x")`) and the literals of a `LogicInbox { events: vec![…] }` written on one line |
| key | `reads` | conditions (`Key`, `Has`, `Compare`, `Text`), any `BbRef` binding |
| key | `writes` | `logic::SetBlackboard` with a literal `key`; a registered task's parameters (written into the entity blackboard before its ticks) |
| key | `watches` | `BlackboardChanged` event arms |
| key | `declares` | a graph local (`local/x`) |
| param | `declares`, `reads` | an animation graph's parameter list; blend spaces, transitions, blend, additive, layer, IK and look-at weights |
| param | `sets` | a registered task's parameter of that name, or a literal string parameter value naming it; code lines `set_float("x", …)` (and `set_int`, `set_bool`, `set_vec2`, `set_vec3`, `set_trigger`) |

`x` and `entity/x` are one key; `local/x` is per graph (each graph's row is its own local).
Events and keys whose name is built at run time (a `format!`, a variable, a name bound to a key) have no
static name and are not found; an inbox push that the line does not name as a logic inbox is not either.

### `editor.logic_find_usages { event | key | param, open? }`

Exactly one of `event`, `key`, `param`. Result `{ kind, name, usages: [{ index, path, doc, how, node,
rule, line, detail }], files, parsed, opened? }`: `doc` is `logic`, `anim` or `code`; `node` the logic
node id as the panel opens the file; `files` the files indexed, `parsed` how many this search had
to parse. `open: <index>` follows that row as a click does and answers `opened: { path, doc, node }`.
Needs no graph open.

| Reason | Meaning |
|---|---|
| `missing_param` | none of `event`, `key`, `param` |
| `bad_value` | more than one of them, an empty or non-string name, `open` not a row index |
| `no_search` | `open` with no answer (cannot happen through this method; the panel's rows) |
| `usage_missing` | `open` names no row of the answer |
| `unsaved_changes` | `open` would replace another graph with unsaved work |
| `open_failed` | the file could not be opened |
| `unknown_node` | the row's node is gone from the open graph (edited since) |
| `no_editor` | `open` names a code row |

## Binding pickers and New handler (LOG-11, COD-03, ADR-13127)

The inspector binds an event or action node by picking from lists instead of typing RON. An event
node has an **Event kind** list (Start, Timer, Key changed, Entity event, Sequence marker, Net
message, Input action) and, per kind, a picker or field: the entity-event name is picked from the
known events (or typed in **New event name**), a changed key from the graph's variables, timer
ticks with number fields. An action node lists its parameters under **Parameters**: each one is a
value of a chosen type (bool, int, float, string) or a variable picked from the graph's
variables with their types (`local/health (int)`); **Add a parameter of this task** offers the parameters
the task is known to take (required ones marked). The task picker lists every known task path. **Advanced: event as RON** and **Advanced: parameters as RON**
keep the text fields for anything the pickers do not cover. Every commit is one undo step.

The lists come from the binding catalog, built when the panel or a method first needs it and again on
**Rescan code** (never per frame; a file whose bytes are unchanged is not parsed again):

| List | Sources |
|---|---|
| tasks | the built-in `logic::*` tasks, the sequencer and audio actions, the engine tasks (`regia_ai::MoveTo`, `logic::CallLua`, the match-rules tasks), the editor's task registry, and the game crate (`<project>/game`): a `#[derive(…BtTask…)]` type is `<crate>::<module>::<Type>`, a `::` string literal on a `register_factory(` or `mark_presentation(` line is a path as written |
| events | the project's `.logic.ron` files (events received and emitted) and the game code's inbox pushes, as Find usages reads them |
| variables | the open graph's locals, declared world variables and entity keys, with their types |
| parameters | the built-in tasks' (as their compiler checks them), the integration actions' and the bridge tasks'; a game task's parameters are whatever its code reads, so none are listed |

Once a game crate was found (`game/Cargo.toml` with a `[package] name`), an action naming a task path
outside the list is an `unknown_task` **error**: the panel, the Problems panel and `editor.logic_state`
list it, and `editor.logic_save` refuses the graph. Without a game crate the list is incomplete and an
unknown task stays a warning.

**New handler** (an action node; type a name in **New handler type name**, then the button) writes a task stub into the game crate
and points the action at it:

- `game/src/logic_handlers.rs` is created on first use with a `register(registry: &mut BtTaskRegistry)`
  function. Each handler adds `registry.register_factory("<crate>::logic_handlers::<Name>", …)` above
  its `// REGIA:LOGIC_HANDLERS` marker and a unit type implementing `BtTask` whose `tick` returns
  `BtStatus::Success`.
- `pub mod logic_handlers;` is added to `lib.rs` (or `main.rs`) above the `// REGIA:SCRIPTS` marker
  once.
- The action's task becomes the new path: one undo step. Undo leaves the written code; the editor
  does not edit game code after writing the stub.
- The external code editor opens at the stub's body (the same command as a log link).

The game calls `logic_handlers::register(&mut registry)` from its plugin with the app's
`BtTaskRegistry`; the answer's `wired` says whether any game file does yet.

### `editor.logic_binding_catalog { refresh?, node? }`

Result `{ tasks: [{ path, source, file?, line? }], events, variables: [{ key, type, scope }],
game_crate: { name, dir } | null, authoritative, files_scanned, revision }`. `source` is `builtin`,
`integration`, `engine`, `registry` or `code`; `file` and `line` (project-relative, 1-based) are set
for code tasks. `type` is `bool`, `int`, `float`, `string` or `null` (an entity key without a declared
default). `refresh: true` rescans first (the Rescan code button). With `node` (an action of the open
graph) the answer adds `node`, `task`, `params: [{ name, kind, required, choices? }]` (`kind` is
`key`, `event`, `entity`, `choice`, `asset` or `any`) and `set`, the keys the node sets now. Needs no
graph open without `node`.

### `editor.logic_new_handler { node, name, open?, dry_run? }`

Result `{ task, path, line, created_file, module_added, wired, dry_run, opened, command?, open_error?,
text }`: `path` is project-relative, `line` the stub's body line, `text` the handlers file as written.
`open: true` starts the code editor as the button does (default false); a failure to start it is
`open_error`, not an error. `dry_run: true` answers the same without writing or editing.

| Reason | Meaning |
|---|---|
| `missing_param` | no `node` or no `name` |
| `bad_value` | `node` not a node id, `name` not a string |
| `bad_name` | `name` is not a type name (a capital letter, then letters, digits or `_`) |
| `unknown_node` | no such node in the open graph |
| `not_an_action` | the node is an event or condition |
| `no_game_crate` | no `game/Cargo.toml` with a package name, or no `lib.rs` / `main.rs` |
| `handler_exists` | the handlers file declares `name` already, or another file declares the task path |
| `write_failed` | a file could not be read or written, or the handlers file lost its marker |

## Graphs on prefab and level entities

An entity can run a graph from data: the reflected `LogicGraphRef { graph, enabled, overrides }` component names a
project `.logic.ron` (and optional starting values for its locals), and `AiPlugin` compiles it into the entity's
`LogicGraph` when the component is added or changed. Saved in prefabs and levels (`logic-graph-ref` v1,
`docs/formats/logic-graph-ref.md`). In prefab edit mode, `editor.prefab_logic { op: "open" | "new" }` (the banner's
Open graph and New graph for this prefab) opens the prefab's graph or creates one next to the prefab and attaches it
in one undo step: see [Prefab logic](prefab-logic.md).

## Match rules nodes (GR-7.6)

`LogicBridgePlugin` registers five match-rules tasks in every build and routes the match session's events into
graphs (spec 102 § 14). No new method and no new error reason: the tasks show in the palette
(`editor.logic_state { palette: true }`, `editor.logic_palette_search { query: "rules" }`), a failure is an
`action_failed` trace line in `logic.status`, and `logic.emit { entity, event: "match.flag_captured" }` raises a
match event by hand when testing a graph (write the `match_<kind>_<field>` keys it reads first).

### Actions

| Task | `set` parameters | Kind |
|---|---|---|
| `rules::AddScore` | `points` (integer, negative takes away) and `team`, or `team` + `seat` (slot), or `entity` (a pawn with `TeamId` + `LedgerSlot`) | sim, host only |
| `rules::EndMatch` | `team` (default `0`), `reason` (default `ended`; `forfeit`, `draw`, `time_limit`, `rounds_won`, `capture_limit_reached`, `hill_score_limit_reached`) | sim, host only |
| `rules::SetTeam` | `team`, `entity` (default this entity) | sim, host only |
| `rules::SetSpawnEnabled` | `entity` (a `PlayerStart`; default this entity), `on` (default `true`) | sim, host only |
| `rules::LockObjective` | `id` (objective entity id), `on` (default `true`) | sim, host only |

"Host only": a peer without authority skips the action like every sim action, and a process in `NetMode::Client`
refuses it (a warning on `regia::logic`, then `action_failed ... refused on a client`). A team score from `AddScore`
sends no event and checks no limit; a seat score sends `match.player_scored` with `match_player_scored_reason` `scripted`.
`EndMatch` with the phase machine on lands on the next session step. `SetTeam` on a seated pawn follows the
session's `teams.switch` policy (the default `never` refuses: `match_team_switch_refused` in the trace line).
`LockObjective` stops pickups, touch returns and captures of a flag and the points of a hill until it is unlocked;
`rules.match_get` shows the locked ids as `board.locked` (absent while nothing is locked).

### Events

Every `MatchEvent` of the fixed step arrives as `EntityEvent("match.<kind>")` on each `MatchEventListener` with a graph
and on the entities the event involves (the unit, the flag's or hill's `ObjectiveEntity`, the seat's pawn):

| Event | Involves | Fields written (`match_<kind>_<field>`) |
|---|---|---|
| `match.flag_taken` | unit, flag | team, objective, unit, tick |
| `match.flag_dropped` | unit, flag | team (the flag's), objective, unit, tick |
| `match.flag_returned` | unit, flag | team (the flag's), objective, unit, tick |
| `match.flag_captured` | unit, flag | team, score, objective, unit, tick |
| `match.flag_auto_returned` | flag | team (the flag's), objective, reason (`timeout`, `drop_check`), tick |
| `match.hill_point` | hill | team, score, objective, tick |
| `match.player_scored` | seat pawn | team, seat, score, reason (`kill`, `death`, `assist`, `objective`, `scripted`), tick |
| `match.seat_left` | seat pawn | team, seat, tick |
| `match.match_over` | none | team, reason (the end reason), tick |
| `match.round_over` | none | team, round, reason, tick |
| `match.phase_changed` | none | reason (the phase), round, tick |
| `match.paused` | none | reason (who paused), tick |
| `match.resumed`, `match.launch_scheduled`, `match.launch_cancelled` | none | tick |
| `match.launched` | none | reason (the mode), tick |
| `match.respawn_at`, `match.eliminated` | seat pawn | team, seat, tick |
| `match.zone_captured`, `match.zone_activated` | zone | team (the new owner; none for an activation), objective, tick |
| `match.zone_point` | zone | team, score, objective, tick |
| `match.wave_started`, `match.wave_cleared` | none | round (the wave index), tick |
| `match.wave_spawn` | none | round (the wave index), score (the count), reason (the archetype), tick |
| `match.coop_ended` | none | reason (`all_waves_cleared`, `objective_reached`, `team_wipe`, `objective_destroyed`), tick |
| `match.racer_checkpoint` | seat pawn, checkpoint | team, seat, objective (the checkpoint), round (the lap), tick |
| `match.racer_lap` | seat pawn | team, seat, round (the lap), score (the lap ticks), reason (`best` for a best lap), tick |
| `match.racer_missed_checkpoint` | seat pawn, checkpoint | team, seat, objective (the checkpoint passed), tick |
| `match.racer_wrong_way`, `match.racer_dnf` | seat pawn | team, seat, tick |
| `match.racer_finished` | seat pawn | team, seat, score (the place), tick |
| `match.zone_phase` | none | round (the stage index), reason (`idle`, `waiting`, `shrinking`, `closed`), tick |
| `match.zone_damage` | unit | unit, score (the damage), tick |
| `match.team_eliminated` | none | team, score (the place), reason (the out cause), tick |
| `match.victory` | none | team (the first winner), reason (the end reason), tick |
| `match.surrender_vote` | seat pawn | team, seat, reason (`yes`, `no`), tick |
| `match.surrender_failed` | none | team, tick |
| `match.row_skipped` | none | round (the row's playlist index), reason (`too_few_players`, `too_many_players`, `missing_content`, `recent`), tick (the launch step) |

The respawn, capture-zone, co-op, race, shrinking-zone and victory events joined the route at the v0.7 roll-up
(ADR-8731), and `row_skipped` with ADR-8881; `MATCH_EVENT_KINDS` lists all 38 kinds and the logic graph editor's
palette shows them. A checkpoint
entity tagged `ObjectiveEntity(<checkpoint id>)` hears its racer events.

The unit is the entity that was that contestant on the fixed step the event happened (the session adapter records it
in `MatchEventUnits`). When that entity has despawned by the time the route runs, nobody hears the event as its unit
and `match_<kind>_unit` is removed, even if a new entity has reused its index. An event the adapter did not send (a
client's replicated copy) has no unit entity either.

Keys are bare entity-scope keys, one set per kind: `match_<kind>_<field>`, for example `match_flag_captured_team`,
`match_flag_captured_unit` or `match_player_scored_reason` (`regia::logic_bridge::rules::match_key`). Per-kind keys keep
a capture's fields when the same step also sends the carrier's `match.player_scored`. A field the event does not carry
is removed. Several events of one kind to one entity in
frame leave the last one's keys. The route runs in `PostUpdate` (once per frame, after every fixed step of the frame), so graphs take the events on their next
tick.

```ron
// On the level's game-mode entity (MatchEventListener), with `door` in its blackboard:
(name: "open_gate", event: EntityEvent("match.flag_captured"),
 condition: Compare(key: "match_flag_captured_team", op: Eq, value: 1.0),
 actions: [(task: "logic::DisableEntity", set: { "target": BbRef("door") })])
```

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.logic_breakpoint_list
editor.logic_breakpoint_set {"kind": "<kind>", "name": "<name>"}
editor.logic_edit
editor.logic_evaluate {"expression": "<expression>"}
editor.logic_find_usages
editor.logic_goto_node {"node": 4294967301}
editor.logic_open
editor.logic_palette_search {"query": "<query>", "from": 4294967301}
editor.logic_save
editor.logic_state
editor.logic_validate
editor.logic_variable_remove {"scope": "local", "name": "<name>"}
editor.logic_variables
editor.logic_variable_set {"scope": "local", "name": "<name>"}
editor.logic_watch
logic.compile {"path": "logic/gatehouse.logic.ron"}
logic.control {"entity": 4294967301, "op": "pause"}
logic.debug {"entity": 4294967301, "pause_on_rule": ["open_door"]}
logic.emit {"entity": 4294967301, "event": "trigger_enter"}
logic.reload {"entity": 4294967301, "path": "logic/gatehouse.logic.ron"}
logic.status {"entity": 4294967301}
logic.world {"board": "gatehouse"}
logic.world_set {"board": "gatehouse", "key": "alarm", "value": true}
editor.logic_binding_catalog
editor.logic_debug_target
editor.logic_hover
editor.logic_new_handler {"node": 1.0, "name": "<name>"}
logic.list
```

## Effect input actions

`logic::SetEffectInput` and `logic::ClearEffectInput` are engine tasks, not presentation actions. They push an order onto the target entity (the graph's entity when `target` is omitted). The client drain writes that order onto the effect copy's runtime layer. They do not edit the effect asset.

`logic::SetEffectInput` takes `input` (name), `value` (a finite float, an integer whose magnitude is at most 2^24, or a Vec3 stored as RGB with alpha 1) and optional `blend_s` (seconds, finite and >= 0, default 0; a float blend). `logic::ClearEffectInput` takes `input` and optional `target`. A bad value, a non-finite number, an integer past 2^24, or a target that is not a live entity fails the task and pushes no order.
