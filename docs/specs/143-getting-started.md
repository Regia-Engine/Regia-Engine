# 143 — Getting started: the new-project wizard, visual gameplay, the agent seat, and the first hour

Status: design (ADR-15278 and correction ADR-15391, proposed). Release: v0.9.4 "Getting started + 2D", before v1.0-alpha.
Builds on: `specs/61` (templates, starter content, learn checklists), `specs/102` (logic graph, built P1–P4),
`specs/125` (assistant onboarding, three working modes), `specs/23` (agent protocol, § 3.9 UI parity),
`specs/96` (book completeness), `specs/19` (editor § 10.19), `specs/81` (UI view-model binding), `specs/86` (2D
toolkit; its v0.9.4 part § 14–22 adds 2D project mode, planar physics and the two 2D game templates). Spec 86 owns
the 2D runtime, the 2D editor mode and the `platformer_2d` and `top_down_2d` templates (§ 20 there); this spec owns
the wizard, the gameplay kit and the move of every gallery template's gameplay into logic graphs, including the 2D
ones once spec 86's template lanes land.

Tags: [REG] exists today, [NEW] added by this spec, [AMEND] changes another spec.

## 1. Purpose and scope

A person who has never used Regia, or an assistant acting for them, should get from nothing to "my game runs, I
changed it, and I exported a build" in about an hour, along one path that serves three kinds of maker:

| Maker | Who drives | What they use |
|---|---|---|
| Agent-driven | the assistant, the maker decides | agent protocol, with every change visible and undoable in the editor |
| Agent-assisted | the maker, the assistant suggests and edits on request | editor plus Agent panel or an outside assistant |
| Agent-free | the maker alone | editor, logic graph, Rust; no agent UI anywhere |

The rule behind this spec is that the agent is an **equal seat**: an assistant and a person use the same tools, the
same undo history and the same permission model, and the game maker chooses whether the assistant drives, assists,
or is absent. Gameplay is authored in two languages only: the **logic graph** (visual, for beginners and designers)
and **Rust** (the engine language and the power-user language). No new scripting language is added.

In scope:

1. The new-project wizard: editor pages, `regia new` flags and prompts, and agent methods, all over one create path
   (§ 3).
2. The visual gameplay path: a gameplay kit of components and logic-graph nodes so that each gallery template's
   gameplay is authored in the logic graph, and the way from graph to Rust (§ 4).
3. The agent seat: modes, what each changes, and the two-way parity rule with its audit and xtask check (§ 5).
4. The first-hour guide: book pages written to be recorded later, each with a headless check (§ 6).
5. Template starter content and its license (§ 7).
6. Implementation lanes (§ 11).

Out of scope: a prebuilt player that runs a project without compiling a game crate (§ 12); a template marketplace;
new logic-graph control flow (loops, functions, custom node authoring inside the graph, all out of scope in
`specs/102` § 12 and still out); a third gameplay language.

## 2. What exists today

| Piece | State | Where |
|---|---|---|
| Templates `blank` (`empty`), `first_person`, `third_person`, `top_down`, `quick`, `net_game` (`net-game`) | built; gameplay is Rust (about 4 300 lines across the `first_person` and `top_down` game crates) | `crates/regia_templates`, `TEMPLATE_IDS`, `TEMPLATE_DESCRIPTIONS` [REG] |
| Shared project writer, separate front ends | `regia_cli::new_project::create` and the editor's `scaffold::create` both use `regia_templates::write_project_dir`; the editor cannot depend on the CLI (both Tools) | [REG] |
| Project browser "New project" | name, folder, a row of template labels, Create | `regia_editor::project` [REG] |
| `editor.new_project { name, path?, template? }` | creates and opens; no `quick` | `agent_ext.rs` [REG] |
| `regia new --list-templates --json` | one line per template | spec 125 § 6.3 [REG] |
| `template.ron` descriptor, `2d` and `ui_only` templates, `project.templates`/`project.new`, `learn.*` | specified, not built | `specs/61` § 2–3, § 8 |
| Starter pack `core` | built: pack, provenance, licenses, attribution, generated textures and meshes; `starter.verify`, `content.starter_list`, `content.starter_credits` | `regia_templates::starter`, `starter_agent.rs` [REG] |
| Logic graph | built: `.logic.ron` v3 (v2 typed variables, v3 comment frames and reroutes), canvas, debug, hot reload, `LogicGraphRef` on prefabs and levels; actions are registered `BtTask`s | `specs/102`, `regia_ai::logic::LOGIC_FORMAT_VERSION` [REG] |
| Agent panel | built: Ask, Propose (staged review), Act; plan approval; Agent Changes panel | `book/agents/agent-panel.md` [REG] |
| UI → agent parity | built: every editor control is an action-registry entry or a classified allowlist row; `agent_parity_scan` fails on unclassified controls | `specs/23` § 3.9, ADR-7307 [REG] |
| Agent → UI parity | not checked | this spec § 5.4 |
| Assistant onboarding | specified: modes 1 (local-first), 2 (co-pilot), 3 (assistant orchestrates); `regia setup` | `specs/125` |

## 3. The new-project wizard

### 3.1 One create path, three front ends

The editor wizard, `regia new` and the agent methods build the same `NewProjectRequest` and call one shared
`regia_templates::create_project` [NEW], using its existing `write_project_dir` for transactional writes.
Lane 2 moves the request, validation and rendering there from the CLI and editor's `scaffold` copy; the CLI
keeps its public `new_project::create` wrapper and re-exports the request. Resolve the engine source in each
front end and pass it explicitly to the shared writer; no Tools → Tools dependency is added. The request
grows [NEW] (alongside spec 61 § 6's fields; abbreviated sketch, public Rust definitions require rustdoc):

```rust
pub struct NewProjectRequest {
    pub name: String,
    pub template: String,             // a template id or alias (§ 3.3)
    pub parent: PathBuf,
    pub gameplay: Option<GameplayChoice>, // None = descriptor's first variant; Some(Visual | Rust) = explicit
    pub starter: Option<StarterChoice>,   // None = descriptor; Some(None | Pack(id)) = explicit (§ 6 of spec 61)
    pub platforms: Vec<PlatformId>,   // empty = host platform, validated against the descriptor
    pub seat: AgentSeat,              // Drive | Assist | Off (§ 5.1); default Assist
}
```

The new fields have defaults through a constructor and `Default`, but adding them breaks existing struct literals:
callers must use `NewProjectRequest::new(name, template, parent)` or add `..Default::default()`. Lane 2 updates
callers and lists this source break under Upgrade. An omitted gameplay choice resolves from the descriptor;
explicit Visual on a Rust-only template returns `gameplay_unavailable`. Until work items 10 and 11 move templates,
their descriptors advertise only Rust. `upgrade-project` adds `seat = "assist"` and `gameplay = "rust"` to older
projects without overwriting explicit values. The `getting_started_walkthrough` test moves with the templates.
The optional choices retain omission until validation knows the template: a type-wide `Default` cannot
choose a different gameplay or starter pack for each template. CLI `--starter on` resolves its descriptor
default; `--starter off` is explicit `Some(StarterChoice::None)`. Defaults must not turn an explicit off into on.

### 3.2 The choices

The wizard asks, in this order. Every answer has a default, so a maker can press Create on the first page.

| # | Choice | Values | Default | Written to |
|---|---|---|---|---|
| 1 | Template | the gallery (§ 3.3), filtered by a 2D / 3D toggle | `first_person` (3D), `platformer_2d` (2D) | the scaffold |
| 2 | Gameplay | **Visual** (logic graph plus gameplay kit) or **Rust** (the same template with its graphs ejected to Rust at creation, § 4.5) | the descriptor's first variant (Visual for completed gallery templates, Rust for Rust-only templates) | `Regia.toml [project] gameplay` |
| 3 | Starter content | on (the `core` pack, plus `core_2d` for 2D templates) or off | on | `specs/61` § 3 |
| 4 | Target platforms | Linux, Windows, macOS, Android, iOS, Steam Deck, Web (the `[platforms]` table of `Regia.toml`); a platform `regia doctor` finds unready shows its fix, it does not block creation | the host OS | `Regia.toml [platforms.*] enabled` |
| 5 | Agent seat | drive / assist / off (§ 5.1) | assist (an assistant that starts the create passes the maker's spec 125 mode instead, § 5.1) | `Regia.toml [agent] seat` |
| 6 | Name and folder | the `project_crate_name` rule (ADR-5643) | `My Game`, the projects folder of spec 125 | the scaffold |

Choices 2–5 have later workflows: Visual to Rust by ejecting (§ 4.5; Rust to Visual requires manual graph authoring), starter
content through `content.starter_install` (`specs/61` § 5, built by work item 12), platforms and seat in **Project Settings** (§ 5.1).

### 3.3 Templates

Each gallery template except the two blanks is a small playable game: a goal, a fail state, a win or score, a
pause menu, save and load, sound, and a smoke test.

| Id | Aliases | Dimension | Gameplay variants | Gallery | Game in one line |
|---|---|---|---|---|---|
| `first_person` | `first-person` | 3D | visual, rust | yes | walk, look, press a button to open a gate, collect three keys, reach the exit before the timer ends |
| `third_person` | `third-person` | 3D | visual, rust | yes | run, jump, collect coins, beat three enemies with a sword combo, reach the flag |
| `platformer_2d` [NEW, spec 86 § 20.1] | `platformer-2d` | 2D | visual, rust | yes | run and jump across a tile level, avoid a patrolling enemy, collect coins, reach the goal; checkpoint respawn |
| `top_down_2d` [NEW, spec 86 § 20.2] | `top-down-2d` | 2D | visual, rust | yes | move in eight directions, fight chasing enemies, find the key, open the locked door |
| `blank` | `empty` | 3D | visual, rust | yes | a lit level, a camera, an empty logic graph on the level |
| `blank_2d` [NEW] | `2d` (the `specs/61` § 2.3 id) | 2D | visual, rust | yes | an orthographic camera, an empty tilemap, an empty logic graph |
| `top_down` | `top-down` | 3D | rust | under "More" | the existing 3D top-down starter (navmesh enemy) |
| `quick` | | 3D | rust | under "More" | one crate, one `main.rs` |
| `net_game` | `net-game` | 3D | rust | under "More" | dedicated server and client |

The four gallery games are deliberately small: one level each, under 1 MB of level data (`specs/61` § 2.4), no
more than 25 logic rules each, and every mechanic built from kit nodes (§ 4.2) or from one clearly marked Rust
node in the template's game crate (§ 4.6), so a beginner sees both paths. The 3D `first_person` and `third_person`
gameplay is rebuilt on the kit; the mechanics the current Rust templates have that the kit does not (the procedural
walking body, foot placement, the combo timing) stay Rust and appear in the graph as template nodes (§ 4.6).

Spec 86 § 20 owns `platformer_2d` and `top_down_2d`: their levels, art, 2D runtime needs and smoke tests. Its
lanes ship each with Rust gameplay plus one logic graph (`coin.logic.ron`, `door.logic.ron`); work item 11 of § 11 here
then moves the rest of their gameplay onto kit graphs and adds the Rust variant, keeping spec 86's smoke tests as
the acceptance. `blank_2d` is this spec's (it writes the `[game2d]` table of spec 86 § 15). The `ui_only` template
of `specs/61` § 2.3 is not part of v0.9.4.

### 3.4 Template descriptor

`specs/61` § 2.2's `template.ron` is built in v0.9.4 [NEW], with four more fields:
`dimension`, `gameplay`, `gallery` and `thumbnail`. Its unbuilt boolean `starter_default` draft becomes
`StarterChoice` so a descriptor can name `core_2d`; no shipped descriptor is rewritten by this design change.

```ron
TemplateDescriptor(
  format_version: 1,
  id: "platformer_2d",
  title: "2D platformer",
  summary: "Run and jump across a tile level, collect coins, reach the goal.",
  kind: Game,
  dimension: "2d",                    // [NEW] "2d" | "3d" (the tag spec 86 § 20.3 uses)
  gameplay: [Visual, Rust],            // [NEW] variants this template can create; first is the default
  gallery: true,                       // [NEW] false = listed under "More"
  thumbnail: "assets/thumbnail.png",   // [NEW] 512x288, CC0 (spec 86 § 20.4's path), shown in the gallery and by `project.templates`
  platforms: ["linux", "windows", "macos", "android", "ios", "deck", "web"],
  features: ["2d", "logic", "kit"],
  starter_default: Pack("core_2d"),
  constraints: [],
  smoke: "tests/smoke.functest.ron",
  min_engine: "0.9.4",
)
```

`TEMPLATE_IDS` and `TEMPLATE_DESCRIPTIONS` become views over the compiled-in descriptors, so `regia new
--list-templates`, the editor gallery, `project.templates` and spec 125's `template` answer list stay one list.
`cargo xtask templates-check` (ADR-2046) gains: every descriptor parses, its thumbnail exists, each listed gameplay
variant creates, builds and passes its smoke test, and the Visual and Rust variants of one template pass the same
smoke test (§ 4.5).

### 3.5 Editor wizard

The project browser's "New project" section becomes a wizard of three pages [NEW]:

1. **Gallery**: cards with the thumbnail, title, one-line summary and a 2D / 3D toggle; "More" expands the
   non-gallery templates. Keyboard: arrows move, Enter picks.
2. **Options**: gameplay, starter content, platforms (with doctor status per platform), agent seat. Each control
   has a one-line explanation under it and a "Learn more" link to its book page.
3. **Name and folder**, then **Create**. Creation runs `create_with_progress` (`specs/61`) and opens the project on
   its startup level with the first-hour checklist (§ 6.3) in the Learn panel.

Every control on the three pages is an action-registry entry or a `method` row (`agent_parity_scan`, § 5.4).

### 3.6 `regia new`

```console
$ regia new "My Game" --template platformer_2d --gameplay visual --starter on \
    --platforms linux,android --seat assist
$ regia new                       # on a terminal: asks the § 3.2 questions in order, Enter takes the default
$ regia new --list-templates --json
```

Without a terminal, `regia new` never prompts: omitted options take the defaults above. The name remains required
on non-interactive calls; a missing name gives a usage error before creating a directory. The JSON list adds
`dimension`, `gameplay`, `gallery` and `thumbnail` per template.

### 3.7 Agent methods

| Method | Permission | What |
|---|---|---|
| `project.templates` [NEW, `specs/61`] | read | the descriptors (§ 3.4) with absolute thumbnail paths |
| `project.new { name, template?, parent?, gameplay?, starter?, platforms?, seat? }` [NEW, `specs/61`] | edit_scene | creates; returns `{ root, crate_name, id, warnings, seat }`; does not open |
| `editor.new_project` [REG, extended] | edit_scene | creates and opens; retains `path` as the parent-directory parameter and its `{ root, warning }` result, gains the other optional parameters of `project.new`, accepts every template id |
| `project.seat` / `project.seat_set { seat }` [NEW] | read / edit_scene | § 5.1 |

Error codes (lowercase, `specs/23` § 4): `specs/61`'s `template_not_found`, `template_unavailable`, `name_invalid`,
`target_exists`, `starter_pack_missing`, plus [NEW] `gameplay_unavailable` (the template has no such variant),
`platform_unknown`, `seat_invalid`, `seat_owner_only` (§ 5.1).

Both create methods validate all choices before writing any file and return the same error for the same invalid
choice. `project.new` uses `parent`; `editor.new_project` keeps `path` for compatibility (never silently ignores it).
Creation and opening are separate outcomes: if opening fails after creation, return the created root and an
open warning; do not remove a successfully created project. The UI invokes the same shared create operation.

## 4. Visual gameplay path

### 4.1 Split of work: components run every frame, graphs decide

A beginner's game needs two kinds of behavior. Continuous behavior (move every frame, follow with the camera,
count down health regeneration) is code that runs each fixed step; it belongs in Rust components that a maker
configures in the Inspector. Discrete rules (when the player touches a coin, add one to the score and play a
sound; when health reaches zero, show the lose screen) belong in the logic graph. The gameplay kit supplies both
halves: kit components, configured with no code, raise named events into the entity's `LogicInbox`, and kit actions
change kit components and game state. Logic graphs stay what `specs/102` built: a compiled rule interpreter with
events, conditions and action chains. No new graph control flow is added.

### 4.2 The gameplay kit (`regia_kit`) [NEW]

A new crate `regia_kit` in `Layer::Gameplay`, re-exported by the umbrella `regia` behind the feature `kit` (on in
every gallery template). It depends on `regia_ai` for `BtTask` and the logic inbox; that same-layer edge is added to
the `check-layers` allowlist by ADR-15278 (the reason `specs/102` § 4.4 routed `CallLua` through the umbrella was to
avoid an unlisted edge, not a rule against listed ones). 2D movement and collision come from spec 86 § 18:
`KitMover2d { style: Platformer }` drives a `platformer2d` actor and `{ style: TopDown }` a kinematic `planar2d`
body.

Every kit action is a registered `BtTask` (so no format change: `specs/102` § 4.4) with a public Rust function of
the same behavior in `regia_kit::api`, which ejected code (§ 4.5) and hand-written Rust call. Sim actions are
deterministic; presentation actions are marked as such (`specs/102` § 8).

| Category | Components (Inspector) | Events raised | Actions (`kit::…`) | Conditions use |
|---|---|---|---|---|
| Input | `KitInputMap` (picks an input-action set) | `InputAction` arm [REG] | `kit::SetInputEnabled` | `Key("input/<action>")` |
| Movement | `KitMover3d { style: FirstPerson \| ThirdPerson \| TopDown, speed, jump, gravity }`, `KitMover2d { style: Platformer \| TopDown, … }`, `KitCameraFollow` | `landed`, `jumped`, `fell_out` | `kit::SetMoveEnabled`, `kit::SetSpeed`, `kit::Teleport`, `kit::Launch`, `kit::MoveTo` (multi-tick), `kit::FacePoint` | `Key("entity/grounded")` |
| Spawn | `KitSpawner { prefab, every_s, max_alive }`, `KitSpawnPoint` | `spawned`, `despawned` | `kit::Spawn { prefab, at }`, `kit::Despawn`, `kit::Respawn` | `Compare("entity/alive_count", …)` |
| Damage and health | `KitHealth { max, team, invulnerable_s }`, `KitDamageOnTouch { amount, team }`, `KitHitbox` | `damaged`, `healed`, `died` | `kit::Damage`, `kit::Heal`, `kit::SetHealth`, `kit::Kill` | `Compare("entity/health", …)` |
| Pickups | `KitPickup { item, amount, respawn_s }`, `KitInventory` | `picked_up` (on the collector) and `collected` (on the pickup) | `kit::GiveItem`, `kit::TakeItem` | `Compare("entity/items/<item>", …)` |
| Triggers | `KitTrigger { shape, filter: Player \| Team \| Tag }` (3D and 2D) | `trigger_enter`, `trigger_exit` (the names of `specs/102` § 3's example) | `kit::SetTriggerEnabled` | |
| Timers | (the `Timer` arm [REG]) | `timer_done` | `kit::Wait { seconds }` (multi-tick), `kit::StartCountdown { key, seconds }`, `kit::StopCountdown` | `Compare("world/game/<key>", …)` |
| UI bind | `KitHud` view model (`specs/81` § 2, registered): `score`, `health`, `health_max`, `items`, `timer_s`, `message`, `lives` | `ui_command` (a button's command) | `kit::SetHud { field, value }`, `kit::ShowScreen { screen }`, `kit::HideScreen`, `kit::ShowMessage { text, seconds }` | |
| Scene change | | `level_loaded` | `kit::LoadLevel { level }`, `kit::RestartLevel` | |
| Save and load | | `saved`, `loaded` | `kit::SaveGame { slot }`, `kit::LoadGame { slot }` (the player-data save path the templates use for quicksave today) | `Key("world/game/has_save")` |
| Audio cue | | | `logic::PlayCue` [REG], `kit::PlayMusic { cue, fade_s }`, `kit::StopMusic` | |
| Game flow | `KitGameState` (world: score, lives, state) | `game_won`, `game_lost` | `kit::AddScore`, `kit::AddLives`, `kit::Win`, `kit::Lose`, `kit::Pause` | `Compare("world/game/score", …)` |

Kit events carry the other party: an event raised by a kit component writes `event/other` (the other entity) and
`event/amount` where it applies, readable by the rule's conditions and bindings for that firing only (§ 4.3).
`HUD` screens are ordinary `.ui.ron` documents whose widgets bind to `KitHud` fields; the templates ship a HUD, a
pause screen, a win screen and a lose screen.

### 4.3 Logic graph additions [AMEND specs/102]

The base already writes v3: v2 added typed variables, v3 comment frames and reroutes. The `event/` scope
changes accepted graph semantics even if its references remain strings. Reserve `.logic.ron` v3 → v4, with
semantic identity migration from v1–v3: update the version, preserve all rules, bindings, typed variables and
editor metadata, and never insert event bindings into an old graph. Canonical serialization is idempotent;
"identity" means unchanged behavior and authored data, not byte-identical text across a version rewrite.
Lane 6 updates the loader, migration-source list, corpus, format guide, fingerprint and `upgrade-project`
dry-run/write paths together. A v3 reader rejects v4 as `unsupported_version`. The batch-3 deadline and the
one-step rule of spec 12 § 4a apply (§ 8); batch 4 cannot authorize this existing-family change.
The runtime currently reads the `event/` scope from v3 files with an unchanged file shape (ADR-15292); the
v4 step above is a separate, still open format-window decision.

1. **Node docs.** `BtTaskRegistry::register_doc(path, TaskDoc { category, label, summary, params: [ParamDoc { key,
   kind, default, help, asset_kind? }], presentation })`. The canvas palette groups by `category` and shows `label`;
   the action inspector shows typed fields (number, text, bool, entity, asset picker for `asset_kind`) instead of a
   raw `set` map; `list_types` and `editor.logic_state` return the docs. Tasks with no doc stay listed under
   "Other" by path, as today. `cargo xtask book-check` requires a doc and an agent-guide mention for every task the
   engine registers under `logic::`, `kit::` and `rules::`.
2. **Self and other targets.** Kit actions' omitted `target` defaults to the graph's own entity;
   `BbRef("event/other")` names the other party of the firing event. Preserve existing tasks' target defaults
   and literal/entity bindings; this is not a new `ActionDef` field. Missing or despawned `other` fails that
   action with a trace reason, never silently targets self.
3. **`event/` scope.** Read-only, filled per firing from the event's payload (`other`, `amount`, `name`, `value`);
   conditions may read it. Each queued event owns its payload; each firing snapshots it for the chain's
   lifetime, including suspension and re-fire. Two same-tick events cannot overwrite each other's payload.
   Non-event bindings retain their existing action-time resolution. Missing fields are absent, not stale.
4. **Quick rule from a component.** In the Inspector, each kit component lists its events with a "+ Rule" button
   that adds a rule with that event arm to the entity's graph (creating the graph and its `LogicGraphRef` if
   missing) and opens the canvas on it: the beginner's way in. Agent method: `editor.logic_edit` with the existing
   `add_event`, `add_action` and `connect` ops as one batch (there is no `add_rule` wire op), plus [NEW]
   `editor.logic_attach { entity }` (create and attach a graph).
5. **Plain-language rule preview.** Each rule card shows a one-sentence reading ("When **trigger_enter** and
   `entity/has_key`, then **Open door**, then **Play cue** `door_open`"), generated from the docs; the same text is
   in `editor.logic_state` (`rules[].sentence`), so an agent can read a graph back to the maker.

### 4.4 Templates are authored in the graph

Each gallery template's gameplay lives in `.logic.ron` files attached through `LogicGraphRef` on its prefabs
(player, enemy, coin, door, goal) and its level (game flow). The template's Rust game crate keeps app composition
(register the kit, register the template's Rust nodes, if any) and nothing else, about 40 lines for the 2D
templates. Each template's book tour page lists every graph and what each rule does.

### 4.5 Graduation to Rust: eject [NEW]

`regia logic eject <file.logic.ron> [--keep-graph]`, `editor.logic_eject { path, keep_graph? }` and a canvas menu item
turn one graph into a Rust module of the game crate (`game/src/logic/<stem>.rs`) plus its registration line.

The reusable generator belongs in `regia_templates::logic_eject` (Pipeline), shared by the CLI, editor and
`create_project`'s Rust-variant path. It consumes graph/task metadata and emits calls to `regia_kit::api`;
runtime kit code does not depend on the generator. This keeps creation/eject over one implementation without
a Tools → Tools dependency or a runtime → Pipeline dependency.

Generated behavior:

- One system per graph, run where the graph ran (the fixed-step logic set), reading the same inbox events through
  the kit's event resource, evaluating the same conditions as plain `if` expressions, and running each action chain
  as a small generated state machine (one enum per rule with a step per multi-tick action), calling
  `regia_kit::api` functions with the literal and blackboard values the bindings named.
- Rule names become function names; the graph's description and each rule's sentence (§ 4.3) become doc comments,
  so the code reads like the graph did.
- Generation is deterministic (same graph, same bytes) and formatted with the workspace rustfmt configuration.
- The `LogicGraphRef` is disabled (with `--keep-graph`) or removed; the eject is recorded in the project's undo
  history as one step and is undoable until the next save. Rust to graph is not automatic.
- Hot reload (`specs/20`) applies to the ejected code like any game code.
- An action with no `regia_kit::api` function (a `logic::` built-in, a `rules::` task, a game's own Rust node) is
  ejected as a call that runs the registered task by path with the same parameters, so every valid graph ejects;
  the generated module lists those calls at the top as candidates to rewrite by hand.

Determinism is defined for the same canonical graph, generator version, task registry and pinned rustfmt
version/configuration; no absolute paths, timestamps or machine names enter output. Stable escaping and
suffixes resolve Rust keywords and identifier collisions (`a-b` versus `a_b`); graph assets with identical
stems get distinct module paths. Repeating eject is idempotent and never overwrites hand-edited Rust.

The generated schedule preserves interpreter order, inbox snapshot/next-tick delivery, timer jitter and RNG
draw order, cooldown, priority/declaration ties, authority checks, budget deferral and accumulated `dt`.
Preserve the task lifecycle (`reset`, per-instance state, `Running`/`Failure`/`Success`) and event snapshots
across multi-tick suspension and re-fire; a bare task-by-path invocation each tick is insufficient. Generated
code and the interpreter share runtime helpers where needed. `--keep-graph` retains the asset as inactive
authored input; exactly one execution path runs. Eject updates references for every instance using the asset.
The canvas operation groups generated files, registration and graph references into one transaction; on an
IO/format failure restore the prior files and references, and undo restores them together. The standalone CLI
uses the same transaction but has no live editor undo stack and reports the files it changed.

The version table's Parked row lists "visual-graph codegen". ADR-15278 unparks it for logic graphs only, as the
graduation path the project decision of 2026-12-12 asks for; Rust generation from other graph editors stays parked.

Choosing **Rust** in the wizard (§ 3.2) runs eject on every graph of the template at creation, so one template
source serves both variants, and `templates-check` runs the same smoke test on both. A trace test runs each gallery
template 600 fixed steps under a scripted input in both variants and compares score, health, items and game state
every 60 steps.
The parity suite also compares per-step traces and sim state for adversarial synthetic graphs (simultaneous
events, cooldowns, suspended/refired tasks, failures, seeded timers, authority and budget deferral); checking
four HUD fields alone cannot establish equivalent execution. Compare two independently generated outputs
and compile the result; no new golden image or re-blessing is required.

### 4.6 The step between: a Rust node

The smaller graduation step is writing one node in Rust and using it in a graph. `regia add node <Name>` and
`editor.code_new_node { name, category? }` [NEW] write `game/src/nodes/<name>.rs` with a `#[derive(BtTask)]`
skeleton, a `TaskDoc`, a test, and the registration line; after the next build or hot reload the node shows in the
palette under **Game**. The 3D templates' combo timing and procedural walking body appear this way, as worked
examples of a Rust node next to kit nodes.

## 5. The agent as an equal seat

### 5.1 Seat modes [NEW]

`Regia.toml`:

```toml
[agent]
seat = "assist"   # "drive" | "assist" | "off"
```

| Seat | Agent UI | Agent edits | Agent panel modes offered | Spec 125 mode |
|---|---|---|---|---|
| `off` | none: no Agent panel menu item, no "Ask the agent" buttons, no suggestion notifications, no agent-related onboarding pages in the Learn panel | none from assistants (see below) | none | the maker installed without an assistant, or chose to stop |
| `assist` | Agent panel, Agent Changes panel, suggestion notifications | staged: every agent edit is a proposal in Agent Changes until the maker accepts it; reads, screenshots and play-tests run directly | Ask, Propose | 1 (assistant teaches) and 2 (co-pilot) |
| `drive` | as assist, plus a "Driving" badge in the status bar with Stop | applied directly to the undo stack, each listed in Agent Changes for review after the fact; builds when the project's profile grants `build` | Ask, Propose, Act | 3 (assistant orchestrates) |

Rules:

- **Same undo history.** Agent edits and the maker's edits share one undo stack [REG]; an accepted proposal becomes
  one normal undo entry [REG]. `editor.undo_to` addresses entries by id for both [REG].
- **Same permissions model.** The seat sets a ceiling on top of `.regia/agent.toml` [REG]: `assist` caps at `read`,
  `play`, `edit_scene` and `assets` with staged review forced on; `drive` caps at the profile. The maker's own UI
  actions are not permission-checked, but they run through the same method handlers as the agent's calls (the
  action registry of ADR-7307), so behavior cannot differ between the two seats.
- **Only the maker raises the seat.** `project.seat_set` from an agent may lower the seat (drive → assist → off)
  and is refused with `seat_owner_only` when it would raise it, like `pref_owner_only` for owner-only preferences.
  Project Settings ▸ Agent and `regia project seat <mode>` (a terminal) can set any value.
- **Off keeps the protocol for the maker's own tools.** The agent protocol is also the test and automation
  interface (`regia test`, smoke tests, CI, the first-hour checks). With seat `off` the protocol stays loopback-only
  and token-protected as today; `regia setup connect` refuses without first changing the seat; and if a client
  still connects, the editor shows one notification ("An agent client connected; your project's agent seat is
  off") with Disconnect and Allow-for-this-session buttons, both also editor commands.
- **Changing seat later.** Project Settings ▸ Agent, `regia project seat`, or `regia setup connect --mode …`
  (`specs/125` § 6.6), which now also writes the seat: `local` ↔ `assist` without a client entry, `copilot` ↔
  `assist`, `orchestrate` ↔ `drive`, `connect --remove` leaves the seat as it was unless `--seat off` is given.

Enforce the ceiling **at dispatch**, for hosted panels, outside clients, MCP and command wrappers, including
`editor.command`: a nested call cannot bypass a seat refusal or staging. `off` rejects assistant calls with
`seat_off` before side effects, apart from handshake, `project.seat` and disconnect. A loopback address and
the ordinary protocol token do not identify the maker's automation. `regia test`, CI and first-hour-run need
a separate, maker-issued automation grant, scoped to that run/project and no broader than the profile; an
assistant cannot mint it or claim it through a request flag. The maker's Allow-for-this-session button issues
that explicit scoped grant without persisting a higher seat. The off-seat connection notification is a local
authorization prompt, the only exception to hiding agent UI; a denied client cannot post notifications.
An automation grant identifies a maker-tool principal at dispatch; its explicit operation scope replaces the
assistant seat ceiling for that principal only, while profile permissions still apply. It cannot persistently
raise a seat or authorize another client. Ordinary assistant tokens always retain seat enforcement.

In `assist`, read/play calls execute immediately within the profile. Every edit requires both its profile
permission and a supported staged transaction; unsupported staging refuses with `seat_staging_unsupported`
without running the handler. Build/package and external process calls are refused by the assist ceiling;
the maker may run them through the CLI/UI. Lowering the seat applies immediately (it is not a staged edit),
invalidates broader session grants, cancels pending proposals and prevents queued edits from applying.
Re-check permissions and seat on proposal acceptance. No client may increase the seat through a command,
settings write or `setup connect`: those elevation operations require the maker's local control path.
`seat_owner_only`, `seat_off` and `seat_staging_unsupported` are documented in the seat agent guide.

### 5.2 What a suggestion is

In `assist`, an assistant suggests in two ways only, both visible and dismissible: a proposal in Agent Changes
(a staged edit with its reason [REG]), and a notification through `editor.notifications_post` [REG] with an
optional "Show me" action that selects an entity or opens a panel. Nothing appears unless an assistant is connected and posts it; the editor itself
contacts no service [REG].

### 5.3 The parity rule

> Every editor action a maker can take has an agent method, and every agent method that changes or shows project
> state has a UI path.

The first half exists (`specs/23` § 3.9). This spec adds the second half and puts both in one report.

### 5.4 Audit of today's tree (base `e660c6eb6f`)

**UI → agent** (`crates/regia_editor/agent-parity-allow.ron`): 2 914 `method` rows, 5 `command`, 17 `confirm`,
22 `os_dialog`, 525 `view_only` and **21 `gap`** rows: 20 in the rig graph panel (Open, New, Save, Reset pose,
Mirror pose and its pose and parameter controls) and 1 in the procgen panel. Each is already listed in
`KNOWN_GAPS` with a follow-up.

**Agent → UI** (new scan, method names from `docs/api-snapshots/editor-agent-methods.txt`, compared with every
`via` of the allowlist and every action-registry `Method`, `OsDialog` and `Confirm` route): of **1 092** editor
extension methods, **684** are named as the route of at least one UI control. The other **408** still need
classification. Count actual allowlist rows and action declarations, excluding comments; include dialog and
confirmation routes (for example, `asset.export_glb` and `agent.shutdown` already have UI paths).

| Group | Typical members | Likely class (§ 5.5) |
|---|---|---|
| mutating | `editor.gizmo_drag`, `editor.mesh_paint_stroke`, `editor.nav_paint_triangle`, `editor.drop_to_floor`, `editor.layout_save`, `editor.collection_add`, `asset.content_lint_apply_fix`, `editor.notifications_post` | mostly `gesture`, `shortcut` or `menu` (reached by viewport drags and keys the button scan does not see); the remainder needs a UI path or a tracked `gap` |
| read-only | `editor.*_state`, `*_list`, lint reports | mostly `panel` (a panel shows the same data) |
| not resolved by the scan | schemas built by constructor functions | classified by hand in the lane |

Do not treat the earlier 97/244/68 source-regex split as permission or mutation coverage. Lane 4 computes the
groups from registered schemas, including constructor-built schemas, and publishes the actual counts.

The runtime schema methods of `regia_agent::schema::METHODS` (play, seeing, scene, logs) get the same treatment;
their UI paths are play-in-editor panels, the Outliner, the Inspector and the Output Log.

These numbers are a heuristic upper bound on agent-only surface, not a gap list: the lane that builds the check
classifies each method and the true `gap` count is its first output.

### 5.5 The check: `cargo xtask seat-parity` [NEW]

A new classified list `crates/regia_editor/agent-ui-paths.ron`, one row per agent method that no UI control names:

```ron
[
  (method: "editor.gizmo_drag", class: gesture, ui: "Viewport: drag a gizmo handle"),
  (method: "editor.layout_save", class: menu, ui: "Window ▸ Layout ▸ Save layout…"),
  (method: "editor.autosave_state", class: panel, ui: "Edit ▸ Preferences ▸ Autosave"),
  (method: "agent.hello", class: protocol_only, note: "session handshake; no project state"),
  (method: "asset.export_glb", class: cli, ui: "regia asset export"),
  (method: "editor.foo_bar", class: gap, note: "no UI; follow-up: <lane or KI id>"),
]
```

Classes: `panel` (read data a named panel shows), `menu`, `shortcut`, `gesture`, `cli` (a `regia` command does the
same), `protocol_only` (session plumbing that reads or changes no project state, or a method an ADR keeps agent-only
with that ADR named in its note, ADR-15328; needs a `note`), `gap` (needs a follow-up). `cargo xtask seat-parity [--json]`, also run by `book-check`:

The rule in § 5.3 includes an explicitly documented CLI path; a `cli` row must name a real command invoking
the same operation, not a generic "use Rust" escape. `protocol_only` cannot classify a project mutation.
Classifications reference stable action/panel/command ids plus display text, and checks validate `gesture`
and `cli` targets too. Gap ratchets compare against a committed integration baseline; editing the current
header alone cannot raise the ceiling. An approved baseline increase needs a decision record and reason.

- reads the editor method snapshot, the runtime schema, the allowlist and the action registry list
  (`editor.actions` output written to `docs/api-snapshots/editor-actions.txt` by a snapshot test);
- fails on a method that is neither named by a UI control nor classified; a classified row for a method that is no
  longer shipped (`stale_row`); a `gap` without a follow-up; and a `panel`, `menu` or `shortcut` row whose `ui`
  names a panel, menu path or shortcut not found in the editor's panel list, menu snapshot or keymap;
- holds a ratchet: the counts of `gap` rows in both directions are stored in the file header and may only fall;
- JSON (`format_version: 1`): `{ ok, counts: { ui_to_agent: {…by class}, agent_to_ui: {…by class} }, findings:
  [ { direction, code, subject, message } ] }` with codes `unclassified`, `stale_row`, `gap_without_follow_up`,
  `ui_path_unknown`, `ratchet_grew`.

The seat lanes (§ 11) add `book/agents/agent-seat.md` and `book/agents/seat-parity.md` and COVERAGE rows.

## 6. The first hour

### 6.1 Pages [NEW]

A new book section `book/start/first-hour/`, listed in `book/SUMMARY.md` before the existing quickstarts. Each page
is short (one screen of steps), names exact menu paths and keys, has the same task done three ways (person in the
editor; person asking an assistant; assistant driving), and ends with "What you learned" and a link onward.

| Page | Goal | Time | Check id |
|---|---|---|---|
| `index.md` | the six steps and the three kinds of maker; links spec 86's 2D first-hour user-guide page as the 2D follow-on | 1 min | |
| `1-install.md` | tools installed; points at `start/install.md` and `start/assistant-setup.md`, does not repeat them | 10–20 min | `fh-1-install` |
| `2-create.md` | the wizard (§ 3): pick `platformer_2d` (the recorded path) or `first_person`, Visual, starter on, host platform, a seat | 3 min | `fh-2-create` |
| `3-play.md` | Play in editor, pause, stop; the smoke test from the Tests panel | 3 min | `fh-3-play` |
| `4-change-visually.md` | open the coin's graph, make a coin worth 5 points, add a rule "when the timer reaches 0, lose" using "+ Rule", play again | 10 min | `fh-4-visual` |
| `5-change-with-agent.md` | seat `assist`: ask for "two more enemies near the goal"; review the proposal in Agent Changes; accept one, reject one; undo; agent-free makers do the same edit by hand from the same page | 10 min | `fh-5-agent` |
| `6-export.md` | package a build for the host (`regia package` / File ▸ Package), run it outside the editor | 10 min | `fh-6-export` |

### 6.2 Written to be recorded

Each page ends with a fenced block a tutorial author records from:

````markdown
```recording
duration: 2m30s
start: editor open on platformer_2d, Play stopped, window 1920x1080, default theme
shots:
  - Content browser ▸ prefabs ▸ coin.prefab.ron, double-click (graph opens)
  - Rule "collect": change kit::AddScore amount 1 → 5
  - Play; collect one coin; HUD shows 5
end: Play stopped
```
````

`book-check` parses the block (fields `duration`, `start`, `shots`, `end`) so a page cannot ship without one. The
names in `shots` must match the menu snapshot and panel names (the same lookup as § 5.5's `ui_path_unknown`).

### 6.3 Headless acceptance

Every check id has a script under `book/start/first-hour/checks/<id>.ron`, run by `cargo xtask first-hour-run [--id
<id>]` [NEW] against a fresh scenario in a unique temporary folder and `regia editor --headless` (step 1 runs `regia doctor
--json` and checks no `error` items for the host). A script is the list of agent-protocol calls a page's steps
imply, each with its expectation, reusing the call-script runner of `specs/125` § 12 (`onboarding-run`) where it
fits:

```ron
FirstHourCheck(
  format_version: 1,
  id: "fh-4-visual",
  needs: ["fh-2-create"],
  calls: [
    (method: "editor.logic_open", params: { "path": "assets/prefabs/coin.logic.ron" }),
    (method: "editor.logic_edit", params: { "ops": [ { "op": "set_binding", "node": 3,
        "key": "amount", "value": { "Literal": { "Int": 5 } } } ] }),
    (method: "editor.logic_save"),
    (method: "editor.play", params: {}),
    (method: "play.pause", params: {}),
    (method: "play.inject_input", params: { "actions": [
        { "action": "Move", "value": [1.0, 0.0], "duration_frames": 60 } ] }),
    (method: "play.step", params: { "frames": 60 }),
    (method: "play.wait_until", params: { "condition": { "resource": "KitGameState", "path": "score",
        "op": "gte", "value": 5 }, "timeout_ms": 20000 }),
    (method: "seeing.screenshot", expect: NotUniform),
    (method: "editor.command", params: { "run": "play.stop" }),
  ],
)
```

`set_binding` is the existing internally tagged `LogicOp` wire shape; typed controls use it too. Lane 11's
recorded fixture must expose node 3 as the collect rule's `kit::AddScore` action (the runner first asserts this
with `editor.logic_state`); node ids are not inferred from a rule name. The fixture binds `Move` and positions
the first coin on that 60-step path. `play.inject_input` accepts `actions`/`events`, not a script name.
`KitGameState` is a new named-resource predicate adapter assigned to lane 7; registering an ECS resource alone
does not make arbitrary resources readable by `play.wait_until`. This example depends on lanes 7 and 11.

`needs` is a dependency DAG: `--id` runs its transitive setup calls in order in the same fresh scenario;
all-checks runs isolate scenarios so a previous score or saved project cannot satisfy a later check. Reject
missing ids and cycles. A wait succeeds only on `satisfied: true`, not merely an RPC success; `play.expect`
must report every assertion passed. Use `play.pause`/`play.step` for fixed-step input runs and state checks;
timeouts bound a hung process, never establish simulation progress. Screenshot checks use lavapipe and
non-uniform pixel assertions, without creating or re-blessing goldens. Lane 14 defines the `expect` schema,
RPC-error handling, cleanup and failure exit status; each call has an explicit expectation or a documented
default of successful RPC completion. Validate scripts against the live schema and decode `LogicOp` values
with the real types, not just a method-name lookup.
Steps that reproduce the maker's own edits (including this visual-edit example) use the maker-tool grant
with the required edit/assets/build operation scope. Step 5's scripted assistant uses a separate ordinary
client token so staging and refusal checks exercise the real assist policy; accepting/rejecting proposals
uses the maker-tool connection. Never grant the scripted assistant the runner's automation credential.

The step 5 script runs with seat `assist` and a scripted client in place of an assistant: it
posts a staged spawn, checks the proposal appears in `editor.agent_changes_state`, accepts one and rejects one, then undoes, checking the entity
count after each. The step 6 script packages for the host with the release profile and runs the packaged binary for
120 frames under the agent protocol with `play.expect` on the HUD. Each page carries a comment naming its check id;
`book-check` fails when a page has no check or a check names a page method that does not exist.

The first-hour run joins the release checklist of v0.9.4 on Linux, Windows and macOS. Android and iOS targets
are packaged from a desktop host (Apple targets on the Mac); the editor never runs on a phone. Their device
run is the platform pass's job. Seat-off runs require the explicit automation grant of § 5.1.

### 6.4 Learn panel

`specs/61` § 8's learn checklists are built for one checklist, `learn/first_hour.checklist.ron`, whose items are the
six pages' steps, ticked by the same predicates the checks use. `learn.list`, `learn.status` and `learn.advance`
[`specs/61`] are added. Seat `off` hides only the agent items of the checklist.
Keep the existing `editor.first_hour` level-building walk-through and `book/agents/first-hour-guide.md`
working; the new six-page project flow is a distinct checklist, not a replacement for its step ids or protocol.

### 6.5 Tutorials against a release (ADR-16894)

A tutorial is a book page whose shell fences are tagged
`sh,tutorial=<step-id>[,optional][,screenshot][,limit=<n>s][,corner=<place>]`. The heading
and the paragraph above a fence are the step's title and text; the agent calls and the `# expect` and `# until`
comments in it are what the step does and what must be true afterwards. `cargo xtask walkthrough --release DIR` runs
the tutorials with the editor and the `regia` of an unpacked release, each in new project, home and settings folders,
and writes a schema 2 report that names the release's version and commit and gives every step pass, fail or skipped.
`book/agents/walkthrough.md` documents the fences, the report and the exit codes.

`tutorials/editor-first-scene.md` (the first hour) and `tutorials/editor-first-material.md` (materials) use the format.
`editor.first_hour`'s own steps differ from the first-scene page, so the two keep separate step lists.

`--record` films the same run (ADR-16955): the editor draws its window into a picture, in a recording profile, at film
time; the step's heading and paragraph are its caption, and a step lasts at least as long as they take to read. The
output is a WebM video, a side file with each step's frames and seconds, and a WebVTT file. A `recording` block
(§ 6.2) stays the plan of a person's own recording and is not read by the runner. `--no-overlay` gives a frame-aligned
picture without captions and keys, and `--retake STEP` films one step from the project a full run kept.

**Published tutorials (ADR-16989).** `regia walkthrough <name>.published.json` runs tutorials again as they were
published, against an installed release and without the repository. The manifest (`<name>.published.json`, format
`published-tutorials`) names each page's published copy, the release it was made with, its recording and its side file. A
failed step has a cause (`control_gone`, `text_changed`, `value_differs`, `timeout`, `crashed`, `command_failed`,
`other`). A step whose checks pass is `changed` when the picture under the control it highlights differs from the recorded
frame by more than the manifest's limit; both frames lie beside the report. The exit code is 1 for a broken tutorial, 3 when
pictures changed and nothing is broken, 2 for a wrong call. A release is not blocked by it.

**Corner region.** `corner=bottom-right:25` in a step's tag keeps an empty 16:9 region of the picture free from that step
on, 25 percent of the width, for something laid over the video when it is cut; `corner=off` ends it. The side file has its
corner, percent and place in pixels for each step. The engine draws nothing in it and uses no camera.

This does not replace § 6.3: a check there is a script beside a page, run against the workspace build, while a
tutorial has no text but the page and tests what was shipped.

## 7. Starter content

### 7.1 What each template needs

| Template | Art | Audio | Source |
|---|---|---|---|
| `first_person`, `third_person` | the existing template art; the `core` pack's generated surfaces and meshes; key, coin, door, flag and enemy meshes | footsteps, pickup, door, hit, death, win, lose, UI click, one music loop | in-repo generators (`regia_templates::starter` mesh and texture generators [REG]) first; the remainder made or generated externally |
| `platformer_2d`, `top_down_2d` | owned by spec 86 § 20.3: small checked-in PNG sprite sheets and tiles, under 256 KiB per template, with a credits entry | sounds from the starter generator (spec 86 § 20.3) | spec 86 template lanes |
| `blank_2d` | none in the template (an empty tilemap) | none | |
| `core_2d` pack [NEW] (starter content on, 2D) | what a maker builds a first 2D game from beyond the template: a player sheet (idle, run, jump, fall, hurt, attack; side and eight-direction), three enemies, coin, key, heart, chest and flag animations, a 47-tile terrain set and a floor-and-wall set for the autotile rules (spec 86), one-way platform and hazard tiles, three parallax background layers, props | jump, land, coin, hit, hurt, death, door, checkpoint, win, lose, UI click; two music loops | in-repo generators first; the rest made by hand or generated externally |
| all gallery templates | HUD icons (heart, coin, key, timer), pause, win and lose screen frames, one UI font, a thumbnail (512x288) per template | | `core` / `core_2d`; thumbnails in each template |

Budgets (`specs/61` § 5): the `core_2d` pack is at most 8 MB source and 4 MB cooked. Pixel art is 16 or 32 px per
tile at one scale per pack, matching spec 86's pixel-art rules; sprite sheets are PNG atlases with a `.atlas.ron`
[REG]. Where `core_2d` and a 2D template need the same sound or icon, the template uses the pack's file when
starter content is on, so one asset is not shipped twice.

### 7.2 License and provenance

- Template code: MIT-0. Every starter asset, thumbnail and sound: **CC0-1.0**. The font, too, must be CC0 (the
  OFL-1.1 allowance of `specs/61` § 4 is not used by v0.9.4's packs, so a game can ship them with no notice at all).
- Content may be made by hand, by the in-repo generators, or with external asset generators. In the repo it is
  ordinary CC0 content: the contributor confirms the output may be dedicated to the public domain under the
  generator's terms, that it does not copy or imitate an existing game's characters, art or music, and that a
  person reviewed and cleaned it up.
- Externally assisted work uses the existing `Authored` origin after human review:

  ```ron
  origin: Authored(author: "Regia contributors"),
  ```

  Record the process in the contribution's provenance note, without a product name. Defer the optional
  `Assisted { author, process }` variant: do not add an enum variant to v1. It would require a new version,
  migrators and `upgrade-project` handling for provenance sidecars and every containing serialized format,
  including `licenses.ron`. This is optional metadata and does not block the content pack.
- `check-provenance` and `starter.verify` gain: every asset under a template folder or a starter pack has a
  provenance sidecar with `license: "CC0-1.0"` (template code `MIT-0`); nothing else is accepted for v0.9.4 packs.

## 8. Formats

| Format | Change | Batch |
|---|---|---|
| `template.ron` v1 | new (compiled in, not a project content format; listed for `check-formats` as an engine format) | 4 (additive) |
| `.logic.ron` v3 → v4 | `event/` scope; semantic identity migrator from v1–v3, `upgrade-project` dry-run/write support | existing-family batch-3 deadline, never additive batch 4 |
| `*.provenance.ron`, `licenses.ron` | existing `Authored` origin; `Assisted` deferred | no change |
| `Regia.toml` | `[agent] seat`, `[project] gameplay`; `upgrade-project` adds `seat = "assist"`, `gameplay = "rust"` to older projects | project manifest |
| `agent-ui-paths.ron`, `checks/*.ron`, `learn/*.checklist.ron` | engine-internal tool files | n/a |

Spec 12 § 4a and ADR-10625 govern format eligibility, independently of the feature release label. The
existing-family batch-3 deadline is rows by 2026-12-16, changes before the 2026-12-19 freeze; additive-only
batch 4 freezes on 2027-01-10 and only accepts eligible new families. The logic v4 extension must be approved
and land within the existing window, respecting its baseline's one-step limit, or wait for the first
post-alpha format-change window. If that cannot happen, the event-dependent kit/visual-template plan is
blocked pending an explicit scope decision. Do not silently replace per-firing payload snapshots with a
mutable entity key: that changes simultaneous-event and suspended-chain behavior. Lane 1 must confirm the
descriptor family's eligibility too; a release renumbering alone does not change any freeze deadline.

**Current planning blocker:** `format-hashes-v0.8.0.ron` records logic v2 and this base already writes v3,
consuming the allowed one-step increase. Therefore the proposed v4 cannot ship against that baseline even
before the calendar deadline. The proposed resolution is to schedule v4 in the first post-alpha change
window after v3 is the baseline; the full event-dependent plan waits with it. An alternative needs an
explicit format-policy decision before implementation (for example, a reviewed fold into an unreleased v3
while retaining its existing fixture). This spec does not grant that exception.

## 9. Determinism and platforms

Kit sim actions use fixed-step time and the graph's seeded RNG (`specs/102` § 8); the 2D movers run on spec 86's
`platformer2d` and `planar2d`, which are on the det-scan lockstep closure. Ejected code is generated from
the canonical graph and pinned tool inputs of § 4.5. Every gallery template builds for Linux, Windows, Android, macOS and iOS (the Mac lanes owe the
Apple checks per `AGENTS.md` rule 10); the 2D templates also build for the Web target of `specs/141` when that
target is enabled. The wizard and first-hour pages are desktop editor only (the editor is desktop-only).

## 10. Performance budget

Kit components add no allocation in steady state (the `specs/102` P4 rule) and stay under 0.05 ms per frame for
100 kit entities on the reference desktop; each kit system has a `tracing` span. The wizard's gallery loads
thumbnails lazily. `regia new` with starter content on stays under 5 s plus the copy time of the pack.
Use a counting allocator after warm-up over fixed steps for movement, timers, triggers and event dispatch,
including suspended chains; exercise spawn/despawn and save/load separately as allocating operations.
Measure the time targets in ignored benchmarks/perf reports, never wall-clock assertions in gated tests.
Ejected systems retain tracing spans. Recoverable IO, invalid user data and stale entity targets return
errors or failed actions, never `unwrap()`/`expect()`. Every new public item has rustdoc; touched crates run
clippy and rustdoc with warnings denied on each applicable platform.

## 11. Implementation lanes

Total: **about 28 lane-days**, well above the ~10 lane-days of one parallel wave, and on top of spec 86's 12
lane-days for the 2D runtime and templates. The longest internal chain is 11.5 lane-days: `v094-gs-logic-node-docs` (2) →
`v094-gs-kit-core` (3) → `v094-gs-kit-ui-level-save-audio` (2) → `v094-gs-templates-visual-3d` (2.5) →
`v094-gs-first-hour-run` (2). It shortens to about 9.5 if lane 8 starts from lane 7's crate skeleton and API on its
first day instead of waiting for the whole lane. Where the date cannot absorb 28, the cut that keeps the owner's
"visual + agent, Rust stays" path whole is about 22: lane 5's agent → UI half moves to v1.0.x with its `gap` rows
listed as known gaps (−1), lane 9 ships `regia add node` without eject, so the Rust variant is the current Rust
template code (−1.5), work item 12 ships the 2D pack without music and with one enemy (−0.5), work item 10 rebuilds
`first_person` only, leaving `third_person` on Rust plus one graph like spec 86's 2D templates (−1.5), and
work item 11's 2D visual conversion is deferred (−1.5 for work item 11; ADR-15278). These savings total 6, giving **22 lane-days**.
The cut keeps the spec-86 2D templates as Rust plus their existing graph and moves `blank_2d` to lane 1.
These are provisional effort estimates, not a release-date commitment: the internal chain excludes spec 86's
external prerequisites and the format-policy blocker. The cut assumes lane 1 absorbs `blank_2d` within its
existing estimate; re-estimate before scheduling if that does not hold.
Only completed visual variants are advertised; Rust creation uses retained Rust template sources until eject
lands, and trace-equality/eject acceptance is deferred with lane 9, not declared passed. The first hour records
`first_person`, using its coin fixture, with the 2D path a follow-on. This is an alternative requiring an explicit
scope decision; the full gallery and eject promises elsewhere describe the 28-day plan. The
seat, parity check, wizard, kit and first hour are not cut.

The acceptance names below are implementation obligations, not tests implemented by this documentation change.
For each lane, preserve an executable negative control on its pre-feature base (a failing behavior assertion
or a missing API/command), then run the same test on its implemented head. Fixture-only checker tests do not
prove feature acceptance on the workspace. In particular, existing v1 migration already passes today: lane 6
must assert the new v4 output plus typed-variable/editor-metadata preservation and idempotent upgrade.
Any deferred acceptance stays marked deferred in the reduced plan.
Record the number of tests actually run: a cargo name filter that selects zero tests is not a passing
acceptance. Negative controls must fail for the intended missing behavior/API, not an unrelated build error.

Every feature lane supplies its method schemas, error codes, success/refusal dogfood checks, a named agent
guide page and `book/COVERAGE.md` rows with its code: lane 2 `book/agents/getting-started.md`, lane 3
`book/agents/agent-seat.md`, lane 4 `book/agents/seat-parity.md`, lane 6 extends `book/agents/logic-graph.md`,
lanes 7–8 `book/agents/gameplay-kit.md`, lane 9 `book/agents/logic-eject.md`, work item 12 extends
`book/agents/templates.md`, work item 14 `book/agents/first-hour.md`. Verify existing page names before
extending them. New methods are proposed here; no runtime surface or guide page is claimed shipped.

| # | Lane | Scope | Size (lane-days) | After | Crates | Planned acceptance (feature assertions fail on base; existing regressions stay green) |
|---|---|---|---|---|---|---|
| 1 | `v094-gs-template-descriptor` | § 3.4: `template.ron` for every template (initially Rust-only descriptors), `TEMPLATE_IDS`/`TEMPLATE_DESCRIPTIONS` as views, aliases, `templates-check` additions | M, 1.5 | — | `regia_templates`, `xtask` | `template_descriptors_parse` (every id has a descriptor with dimension, gameplay, thumbnail); `list_templates_json_has_dimension` |
| 2 | `v094-gs-new-project-wizard` | § 3.1–3.3, 3.5–3.7: request fields, `regia new` flags and prompts, editor wizard pages, `project.templates`, `project.new`, extended `editor.new_project`, error codes | M, 2 | 1 | `regia_templates`, `regia_cli`, `regia_editor` | `new_project_seat_platforms_written`; `regia_new_prompts_on_tty` (pty test); `project_new_gameplay_unavailable`; `wizard_controls_classified` (parity scan) |
| 3 | `v094-gs-agent-seat` | § 5.1–5.2: `[agent] seat`, Project Settings ▸ Agent, `regia project seat`, `project.seat`/`project.seat_set` with lower-only rule, seat ceilings on hosted sessions and outside clients, the seat-off notification, spec 125 `connect` mapping, `upgrade-project` | M, 2 | 2 | `regia_editor`, `regia_cli`, `regia_agent` | `seat_off_hides_agent_panel`; `seat_set_raise_refused_seat_owner_only`; `assist_forces_staged_review`; `seat_off_client_notification`; off dispatch denied across transports; spoofed automation grant denied; assist unsupported staging denied; queued edit refused after lowering |
| 4 | `v094-gs-seat-parity-check` | § 5.4–5.5: `agent-ui-paths.ron` with every method classified, `cargo xtask seat-parity`, `editor-actions.txt` snapshot, book-check hook, book page, COVERAGE row | M, 2 | — | `xtask`, `regia_editor` | `seat_parity_unclassified_fails` (fixture); workspace run has zero findings; removing one row fails and names the method |
| 5 | `v094-gs-parity-ui-gaps` | close the 21 `gap` rows (rig graph panel 20, procgen 1) with methods, and the `gap` rows lane 4 finds in the agent → UI direction (UI for each, or an ADR per method that stays agent-only) | M, 2 | 4 (for the second half) | `regia_editor` | `KNOWN_GAPS` empty; seat-parity `gap` counts 0 both ways |
| 6 | `v094-gs-logic-node-docs` | § 4.3: `TaskDoc` registration and palette grouping, typed action inspector, kit self target, `event/` scope and `.logic.ron` v4 migrator, "+ Rule" from components, `editor.logic_attach`, rule sentences | M, 2 | — | `regia_ai`, `regia_editor` | `palette_groups_by_category`; `logic_v1_v2_v3_migrate_to_v4_preserving_data` (also upgrade dry-run/write idempotence); `event_other_binding_resolves`; `logic_state_has_sentences`; book-check fails on an undocumented `logic::` task |
| 7 | `v094-gs-kit-core` | § 4.2 first half: `regia_kit` crate, layer allowlist entry, input, movement 3D, triggers, health and damage, pickups, timers, game flow, `regia_kit::api`, task docs, agent-guide page | L, 3 | 6 | `regia_kit`, `regia` | `kit_trigger_raises_event_with_other`; `kit_damage_to_zero_raises_died`; `kit_pickup_counts_items`; `kit_steady_state_no_alloc`; determinism replay of a kit scene |
| 8 | `v094-gs-kit-ui-level-save-audio` | § 4.2 second half: `KitHud` view model and HUD/pause/win/lose screens, scene change, save and load, music, spawn and spawners, 2D movement components over spec 86 § 18 | M, 2 | 7; spec 86 `v094-2d-planar-physics` for the top-down style | `regia_kit`, `regia_ui` | `kit_sethud_updates_bound_label`; `kit_save_load_round_trip`; `kit_load_level_raises_level_loaded`; `kit_mover2d_platformer_jump_height` |
| 9 | `v094-gs-logic-eject` | § 4.5–4.6: `regia logic eject`, `editor.logic_eject`, generator, undo step, `regia add node`, `editor.code_new_node` | M, 2.5 | 7 | `regia_templates`, `regia_cli`, `regia_editor`, `regia_kit` | `eject_is_deterministic` (two generated byte streams, keywords and colliding names); `ejected_crate_builds`; `eject_trace_matches_graph` (600 steps); `add_node_shows_in_palette_after_reload` |
| 10 | `v094-gs-templates-visual-3d` | § 4.4: rebuild `first_person` and `third_person` gameplay as graphs on the kit, template Rust nodes, new tours, Visual and Rust variants (the Rust-variant check is added by whichever of lanes 9 and 10 lands second) | L, 2.5 | 7, 8 | `regia_templates` | `templates-check` passes both variants of both templates; `template_rules_at_most_25`; trace equality across variants |
| 11 | `v094-gs-templates-visual-2d` | move the gameplay of spec 86's `platformer_2d` and `top_down_2d` onto kit graphs (keeping their levels, art and smoke tests), the Rust variant, the `blank_2d` template, tour pages | M, 1.5 | 8, 9; spec 86 `v094-2d-template-platformer` and `v094-2d-template-top-down` | `regia_templates` | spec 86's two smoke tests pass on both variants; `template_rules_at_most_25`; `blank_2d_writes_game2d_table` |
| 12 | `v094-gs-starter-content-2d` | § 7: `core_2d` pack (sprites, tiles, parallax, icons, font, SFX, music), 3D template audio gaps, 3D and blank thumbnails, existing `Authored` provenance, CC0-only check | M, 1.5 | — (content can start now) | `regia_templates`, `xtask` | `starter_verify_core_2d`; `provenance_rejects_non_cc0_in_v094_packs`; `authored_origin_round_trip` (existing regression, not new-feature acceptance); budget test under 8 MB / 4 MB |
| 13 | `v094-gs-first-hour-book` | § 6.1–6.2: the seven pages, recording blocks, SUMMARY entry, template tour updates, book-check parsing of `recording` blocks | M, 1.5 | 2, 3, 6 (text can start now; names fixed when those land) | book, `xtask` | book-check fails on a first-hour page with no `recording` block or no check id |
| 14 | `v094-gs-first-hour-run` | § 6.3–6.4: check scripts, `cargo xtask first-hour-run`, scripted assist client, packaging step, learn checklist and `learn.*` methods, release-checklist row | M, 2 | 2, 3, 10, 13 | `xtask`, `regia_editor` | `first-hour-run` passes all six checks on Linux; fails on the base (no wizard options, no seat); bad op/input payload rejected; dependency cycle and false wait fail; scenario state isolated |

Orders that matter: lanes 1, 4, 6 and 12 start at once; work item 13's text starts at once. Lane 11 waits for spec 86's
template lanes. Lane 14 first runs the first hour on `first_person` (work item 10) and switches the recorded path to
`platformer_2d` when work item 11 lands. If spec 86's template lanes land before lane 1, they write their `dimension`
tag into the descriptor shape of § 3.4 and lane 1 picks it up; lane 1 owns the descriptor format.

Lane dependencies distinguish scaffolding from final acceptance: lane 1 can land Rust-only descriptors
without lane 9, but every advertised variant must work at that commit. Lane 2 owns shared request types and
manifest defaults; lane 3 owns runtime seat enforcement. Lane 12 supplies final thumbnails before lane 1
closes its thumbnail-existence acceptance. Lane 13 initially checks recording blocks/check ids; work item 14
closes the script-existence/live-method checks. Lanes 10 and 11 require lane 9 for full Rust-variant trace
acceptance; until then advertise retained Rust sources only and record the generator check as owed.
No lane marks its staged acceptance complete from a placeholder or missing dependency.

Heavier checks owed to integration: `cargo xtask check-formats --update` (lane 6 only after the format blocker is resolved), `templates-check` on all
hosts (lanes 1, 10, 11), the Mac build and test (lanes 7–11, rule 10).

## 12. Not in v0.9.4

- A **prebuilt player** that runs a Visual project without compiling its game crate: it removes the first build
  from a beginner's path, but needs every kit node and engine feature compiled into one shipped binary and a
  project format with no Rust crate; it needs its own spec. Until then `regia setup`'s `warm_build` step
  (`specs/125`) hides the first build (parked; ADR-15278).
- Graph → Rust round trips (Rust back to graph; parked, ADR-15278).
- A visual node for every engine system: the kit covers the gallery templates' mechanics; anything more is a Rust
  node (§ 4.6) or a later kit release (parked; ADR-15278).

## 13. Provenance

The kit, the wizard, the seat model and the eject generator are designed from Regia's own specs and code: the
logic graph (`specs/102`), the action registry and parity scan (ADR-7307, ADR-7452, ADR-7747), the Agent panel modes
and staged review (`specs/23` § 5), and assistant onboarding (`specs/125`). No outside engine's source or design
documents were used. Logic-to-code generation is ordinary compiler practice (each rule lowered to a function, each
multi-tick chain to an explicit state machine); `docs/provenance.md` gets one row when the generator lands.

### 5.1 implementation clarification: connection class and cooperative control (ADR-15390)

The seat is cooperative control, not a sandbox or a security feature. An assistant with shell access
can invoke `regia project seat drive` or edit `Regia.toml`. Setup connect mints an assistant credential
separate from the project automation token. The authenticated token determines the client class;
request names and role labels never raise it. Each outside assistant connection has an implicit
session in the existing Propose queue, so hosted and outside clients share approval behavior.

Assist applies Read and Play directly and stages editor EditScene/Assets calls. History and disk
operations (`editor.undo`, `editor.redo`, `editor.save`/`editor.save_level`) and world replacement
cannot join a proposal transaction and return `session_propose_live_unsupported`. Mutations outside
`editor.*` return the same code, except proposal creation/rejection, notification posting and seat
lowering. Build/Tools are above the assist ceiling. Review approval and session controls belong to
the maker in every seat. Drive/Act otherwise uses the profile. Allow-for-this-session grants assist
behavior to that connection without modifying the manifest. The table and examples are in
`book/agents/agent-seat.md`.

Implementation correction (ADR-15390, following ADR-15391): the ordinary project token is an assistant
credential, not an automation exemption. Maker-launched runs use separate in-memory grants scoped to
methods, permissions and project lifetime. Lowering cancels proposals and session allowances and revokes
run grants. Unsupported Assist transactions return `seat_staging_unsupported`; the earlier clarification's
`session_propose_live_unsupported` spelling and project-token exemption are superseded.
