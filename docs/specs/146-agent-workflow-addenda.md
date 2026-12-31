# 146 — Agent workflow addenda: turns, brief, previews, playtests, tuning, presence

Status: proposed (ADR-16384). Docs only: nothing here is built. Each section is one build change (§ 11 lists them by
value). The ideas behind this spec come from public user documentation of a browser-based AI game maker, recorded as an
idea credit in `docs/provenance.md`; every name, method, format and piece of UI text here is Regia's own, written in
Regia terms (`docs/01-cleanroom.md` § 2, § 3.4). The idea check, with what Regia already has and what was rejected, is
`reports/ideas-unity-spark-agent-workflow.md`.

Markers: **[REG]** exists today (cited); **[NEW]** added by this spec.

This spec extends, and never overrides, `specs/23` (agent protocol), `specs/19` (editor), `specs/41` (functional tests),
`specs/127` (co-editing presence), `specs/138` (model-driven assets), `specs/140` (iOS) and `specs/143` § 5 (agent
seats). The hosted Agent panel and its child line protocol are as documented in `book/agents/agent-panel.md` [REG].

## 1. Shared rules

- **Rule 8 applies to every lane.** Each new method gets a `MethodSchema` (runtime methods in
  `crates/regia_agent_core/src/schema.rs`, editor methods in the owning module's `methods()`), a `book/agents/` page ending
  in `## Example calls`, a `book/SUMMARY.md` line and a `book/COVERAGE.md` row (§ 2 runtime or § 5 host extension
  methods), an `agent_parity::ACTIONS` entry for every new UI control, a `GUIDE_TOPICS` entry, and refreshed
  `docs/api-snapshots/`. New result keys follow the agent-result checklist (schema, page, coverage).
- **Error codes** are lowercase ASCII, digits and `_`, listed in the page's `## Errors` table.
- **Child line protocol stays version 1.** New child → editor kinds are additive: a v1 editor ignores unknown kinds
  ([REG], `agent-panel.md` "Other output is ignored"). New editor → child kinds are sent **only** to a child that
  announced them in a `{"kind":"accepts","kinds":[...]}` line [NEW] (at most 32 names, each ≤ 32 bytes), so a v1 child
  never receives a line it does not know. An `accepts` line with invalid fields stops the session, like any
  recognized kind with invalid fields [REG].
- **Permissions.** No new permission class. Every method states its class; owner-only actions refuse hosted callers
  with the existing `session_owner_only` [REG].
- **No new dependency.** No lane in this spec adds a crate dependency.
- **Every platform.** Editor features are desktop-only [REG] (AGENTS.md § 5); § 8 is runtime code and must build for
  Linux, Windows, Android and macOS (Mac check owed, rule 10), and iOS (Mac check owed).

## 2. Agent turns, authored history and history markers [NEW]

### 2.1 What exists [REG]

One shared undo stack (`specs/19` § 1), explicit transactions (`editor.transaction_begin/_commit/_abort`,
`crates/regia_editor/src/undo_agent.rs`), `editor.undo_to {entry}` with stable entry ids and the audit row's
`undo_entry` (`agent-panel.md` "Attention and undo audit links"), Propose approvals as one entry labeled
`Agent proposal (N calls)`, per-document version history with `editor.versions/_preview/_restore`
(`crates/regia_editor/src/version_history.rs`, `book/agents/editor-autosave.md` "Version history"), and Git through
`editor.vcs_*`.

### 2.2 Gaps this section closes

1. An agent's turn is one undo entry only if the agent opens a transaction itself.
2. `editor.history` entries carry no author and no time.
3. There are no user-named points to return to, and no restore across several documents at once.
4. A hosted session cannot be told "undo what you just did and try that again".

### 2.3 Agent turns

A **turn** is the span of one hosted session's work on one owner message: it opens when the editor delivers a `send`
`text` (or an approved plan) to the child, and closes when the child prints `{"kind":"turn_end"}` [NEW], prints a
`question`, emits a new `plan`, exits, or is stopped. An external (non-hosted) client opens and closes turns itself
with `editor.agent_turn { action: "begin" | "end", label? }` [NEW] (edit_scene).

- While a turn is open, every undo entry the session's calls create is tagged with the turn id (`turn: u64`, session-
  local, monotonic). Entries are **not** merged into one: the owner can still step back inside a turn.
- **Undo turn** (Agent panel button on the session's last turn, and on any turn in the transcript; protocol
  `editor.agent_sessions { action: "undo_turn", session, turn? }` [NEW], owner-only, default the latest closed or
  open turn) calls the existing `editor.undo_to` with the turn's first entry. It refuses with `turn_not_undoable` when
  an entry after the turn's first entry belongs to someone else (a manual edit, another session) unless `force: true`
  is passed; the panel shows "Later edits by you or another session would be undone too" with **Undo them as well**.
- **Stop mid-turn.** Stopping a session with an open turn closes the turn and keeps its entries (nothing is undone
  silently); the panel shows **Undo the interrupted turn** on that turn.
- **Retry turn** (`action: "retry_turn"`, owner-only) undoes the turn as above, then sends the turn's original message
  again with `{"kind":"message","retry_of":<turn>,...}` (the `retry_of` field is sent only to a child that accepts
  `retry`). Editing the message before resending is the panel's text field prefilled with it; the protocol takes an
  optional `text` override.
- Turns are recorded in the session history file as an optional `turn` field on message rows (§ 2.6).

### 2.4 Authored history entries

`editor.history` entries gain `author` [NEW]: `{ kind: "user" | "agent" | "collaborator" | "tool", client?, session?,
turn?, participant? }` and `utc_unix_ms`. The Undo History window shows a small author column ("You", the agent's
configured name, a collaborator's display name) and the time. Entries recorded before an editor restart are not kept
(the undo stack is in memory [REG]), so no migration applies.

### 2.5 History markers

A **marker** is a user-named point in project history [NEW].

- `editor.history_mark { name, note? }` (edit_scene; a hosted caller may create markers but never delete them):
  writes a version (§ 2.1, source `marker` [NEW]) of every open level and every dirty or open asset document, all
  sharing one marker id, and records the marker in `.regia/history/markers.ron` (§ 2.6). It also records the current
  undo entry id so the in-session part can use `editor.undo_to`. Name: 1–64 bytes, no control characters; duplicate
  names are allowed (markers are listed by time).
- `editor.history_markers { action: "list" | "rename" | "delete" | "restore", marker?, name? }`: `list` is read;
  `rename`/`delete` are owner-only; `restore` is owner-only and needs `confirm: true` (it replaces several documents).
  Restore puts every document of the marker back through the existing per-document restore path (each document's
  unsaved edits first kept as `before_restore` [REG]) **inside one undo transaction**, so one Undo brings all of them
  back. Documents created after the marker are listed in the result as `not_in_marker` and left alone; the result says
  so and the panel shows them. Files outside the editor's documents (game Rust code, raw assets) are not covered: the
  result lists `outside_history: true` and, when the project is a Git repository, offers `editor.vcs_*` [REG].
- **Retention.** Marker versions are kept until their marker is deleted; they count toward `history.max_mb` but are
  pruned last, after every autosave and save version. A marker whose versions were all pruned (store over budget with
  nothing else to prune) is listed with `incomplete: true`.
- **Agent use.** An agent should mark before a large change (the guide says so). A hosted session's plan approval may
  create a marker automatically when the preference `agents.mark_before_plan` [NEW] (default on) is set; the marker is
  named after the plan's first step.
- **Collaborators.** In a co-editing session (`specs/127`), only the host may restore a marker, and the restore goes
  out as ordinary edits; guests may create markers locally.

### 2.6 Data and format impact

- `.regia/history/markers.ron` [NEW]: `(version: 1, markers: [(id, name, note, utc_unix_ms, undo_entry, author,
  versions: [path])])`. Editor-local state like the rest of `.regia/history/` [REG], not a content format: it is not in
  `specs/12` § 4a and needs no migrator; an unknown `version` is skipped with a warning and the markers window says so.
  Still add `docs/formats/history-markers-ron.md` and fuzz corpus with hashes, because the editor parses it.
- Version file names gain the source `marker`; older editors list unknown sources as-is [REG behavior to verify in the
  lane; if they refuse, the lane adds the tolerance].
- Session history rows (`.regia/agent_sessions/*.jsonl`, `format_version: 1`) gain an optional `turn`. Readers ignore
  unknown fields; if the current reader is strict, the lane bumps it to `format_version: 2` and keeps reading 1.

### 2.7 Tests and acceptance

- `cargo test -p regia_editor --lib agent_turns`: a fixture child makes three `editor.spawn` calls in one turn and
  prints `turn_end`; `undo_turn` restores the world snapshot exactly; a manual edit after the turn makes `undo_turn`
  refuse with `turn_not_undoable`, and `force: true` undoes both.
- `retry_turn` resends the same text and the fixture sees `retry_of` only after it printed `accepts`.
- Stop mid-turn keeps the entries; the transcript shows the interrupted turn.
- `editor.history` entries show `author.kind` `user` for a UI edit and `agent` with `client`/`session`/`turn` for an
  agent edit.
- Markers: mark, edit two levels and a material, restore with `confirm: true` → all three documents equal the marker's
  versions; one Undo returns all three to the pre-restore state; restore without `confirm` refuses
  `marker_confirm_required`; a hosted caller's `delete` refuses `session_owner_only`.
- Agent-protocol check (dogfood, rule 8): a `regia agent` script marks, applies `scene.apply_edits`, restores,
  and `play.expect`s the original entity count.
- Errors: `turn_not_undoable`, `turn_not_found`, `turn_open` (begin while open), `marker_not_found`,
  `marker_confirm_required`, `marker_bad_name`, `marker_incomplete`.

### 2.8 Pages and effort

Pages: extend `book/agents/agent-panel.md` (turns), extend `book/agents/undo-redo.md` (authors), new
`book/agents/history-markers.md`; user guide `book/user-guide/editor-guide/undo-history.md` gains authors and markers.
Effort: one editor work item, about 1.5 to 2 calendar days, driven by `regia_editor` test builds (each lib-test cycle is
15 to 25 minutes on a shared build slot) and the restore-path tests across level and document kinds.

## 3. Project brief [NEW]

### 3.1 What exists [REG]

The engine's `AGENTS.md`, `CLAUDE.md` and `llms.txt` (`specs/125` § 4), a short template `AGENTS.md` pointing at the
engine's (`specs/125`, work item 43), `project.info` with identity only (`schema.rs`, `project.info`), and `agent.guide`
topics compiled into the binary. Nothing describes **the game**: its goal, rules, look, controls and limits.

### 3.2 The brief file

`brief.md` at the project root [NEW]: plain Markdown the owner and agents both edit, versioned with the project. It is
not a RON format and is never parsed for meaning; the engine only reads its headings. `regia new` and
`editor.new_project` write it from the template (`regia_templates`), with these suggested level-2 headings and one
short line under each from the template's description:

`Goal`, `How the player wins`, `How the player loses`, `Controls`, `Look and sound`, `Platforms`, `Limits`
(for example "no online play", "60 fps on Mobile Low"), `Not now` (ideas parked on purpose).

Headings are suggestions; any Markdown works. An existing project without `brief.md` keeps working: every surface
below treats a missing brief as empty and says how to create one.

### 3.3 Surfaces

- `project.brief` [NEW] (read): `{ exists, path, bytes, revision, sections: [{ heading, level, text }], text,
  truncated }`. `revision` is the BLAKE3 hash of the file (hex, first 16 bytes); `text` is at most 64 KiB
  (`truncated: true` above that). MCP resource `regia://project/brief` [NEW] with the same text.
- `project.info` gains `brief: { exists, revision }` [NEW], so an agent learns of a brief from the call it already
  makes first.
- Edits go through files: an agent changes `brief.md` with `review.propose` [REG] (always staged, since the brief steers
  every later session) or, in Act mode, the editor's text document path. `editor.brief_open` [NEW] (read) opens it in
  the editor's text view.
- **Hosted sessions.** The editor sets `REGIA_PROJECT_BRIEF` [NEW] (absolute path, only when the file exists) in the
  child's environment, beside the four session variables [REG]. A child that accepts `brief` gets
  `{"kind":"brief","revision":"…","text":"…"}` once after the first `mode` line and again (`brief_changed`) when the
  revision changes, debounced to one per 2 s. Text over 16 KiB is not sent; the line carries `truncated: true` and the
  child reads `project.brief`.
- **One session per feature.** The Agent panel's Start row gains **New session for a task…** [NEW]: it asks for a task
  title, starts the configured command, and sends the title as the first message after the brief. The user guide says
  why: a long conversation loses early detail; one session per feature keeps each one short, and the brief carries what
  every session needs. A session list groups sessions by title.

### 3.4 Data and format impact

`brief.md` is a user file, not an engine format: no version, no migrator. The template change adds one file to each
template; template snapshot tests (`regia_templates`) are updated with the reason in the commit. The public user
`AGENTS.md` draft (`dist/public-root/AGENTS.md`) gains one line: "Read `project.brief` before changing a project."
That file has a length lint (`specs/125` § 12.4: under 200 lines); keep it under the limit.

### 3.5 Tests and acceptance

- `regia new --template third_person` writes `brief.md` with the eight headings; `project.brief` returns them as
  sections; `project.info.brief.exists` is true.
- A project with no brief: `project.brief` returns `exists: false`, no error; the panel shows **Create brief**.
- A fixture child that accepts `brief` receives it after `mode`; editing the file sends `brief_changed` once within
  3 s; a child that does not accept it receives nothing new (checked by the fixture's strict line parser).
- Agent-protocol check: `regia agent call project.brief '{}'` on the sample game's template returns non-empty
  sections.
- Errors: `brief_too_large` (only for `editor.brief_open` over the text view limit), `brief_unreadable`.

### 3.6 Pages and effort

New `book/agents/project-brief.md`; `book/start/` getting-started page gains a "Write a brief" step;
`book/user-guide/editor-guide/agent-panel.md` gains the task-session button. Effort: one lane, about 1 calendar day,
driven by the template snapshot tests and the editor fixture-child tests.

## 4. Whole-proposal preview [NEW]

### 4.1 What exists [REG]

Plans close the mutation gate until approved; Propose mode stages `editor.*` calls with a parameter-only preview that
is "a guide, not a dry run" (`agent-panel.md` "Propose and staged calls"); `review.propose` stages text-file change
sets with diffs; `dry_run` on methods that list it (`specs/23` § 3); seats with forced staging are specified in
`specs/143` § 5 (not built).

### 4.2 The gap

Before approving staged calls, the owner cannot see what they **do**: which entities appear, move or change, and what
the viewport looks like afterwards.

### 4.3 Preview

`editor.agent_sessions { action: "staged_preview", session, items? }` [NEW] (owner-only, read for the caller; it
changes nothing that survives the call):

1. Refuses with `session_staged_busy` while an undo transaction is open [REG code].
2. Captures a world snapshot (the existing scene snapshot used by the Propose tests) and, when a viewport is open, a
   screenshot of the active viewport through the existing viewport capture path, with the `agent_changes` overlay (§ 7.3) off.
3. Opens a transaction, runs the chosen staged calls through the approval path [REG] (same dispatcher, permission
   checks and `staged_ref` resolution) **with audit and provenance writes suppressed**, captures the after snapshot and
   screenshot, then **aborts** the transaction.
4. Returns `{ ok, failed_at?, error?, diff: { added: [{guid, name}], removed: [...], changed: [{guid, name,
   components: [{type, fields: [{path, before, after}]}]}] }, screenshots: { before?, after? }, elapsed_ms }`. The
   diff is reflection-based, capped at 500 entities and 50 fields per entity (`truncated: true` beyond). Screenshots
   are written under `.regia/agent_sessions/preview/` and pruned to the newest 16.

The panel's staged list gains **Preview checked calls**: a side-by-side before/after image and the diff tree; Approve
and Reject stay where they are. A preview that fails shows the failing call; nothing was applied.

**Why abort, not a separate world.** The approval path already runs staged calls in one transaction and reverts on
failure [REG]; previewing through it means a preview can never disagree with what approval would do. The world after
the abort must equal the snapshot from step 2 (a test pins this); any method whose side effects escape the undo stack
(files, processes) is already unstageable (`session_propose_live_unsupported` [REG]) and so cannot reach the preview.

For external MCP clients, the same preview applies to staged calls once `specs/143` § 5 seats are built; until then
external clients use `dry_run` and `review.propose` [REG].

### 4.4 Tests and acceptance

- `staged_preview_shows_spawn_and_move_and_leaves_the_world_unchanged`: stage a spawn and a transform edit; preview
  returns one `added` and one `changed`; the world snapshot after equals before; the undo stack depth is unchanged; the
  audit log has no new rows.
- A staged call that fails in preview returns `ok: false, failed_at` and the world is unchanged.
- Preview then Approve gives a world equal to the preview's after snapshot (entity guids aside from new ones).
- Keyboard: **Preview checked calls** reachable with Tab and Enter (parity entry).
- Agent-protocol check: a `regia agent` script in Propose mode stages two calls, previews, and asserts `diff.added`.
- Errors: `session_preview_no_viewport` (screenshots requested with no viewport; the diff is still returned),
  `session_preview_too_large`.

### 4.5 Pages and effort

Extend `book/agents/agent-panel.md` ("Previewing staged calls"). Effort: one editor work item, about 1 to 1.5 calendar days,
driven by snapshot-diff tests and one GPU screenshot test on a card host.

## 5. Playtest checklists [NEW]

### 5.1 What exists [REG]

The agent already plays: `editor.play/stop`, `play.inject_input`, `play.wait_until`, `play.expect`, `play.step`,
`play.pause` (`book/agents/testing.md`), functional tests `.functest.ron` with `functest.run/create/bless`
(`specs/41`), and `seeing.screenshot`. What is missing is the hand-off to the human: a list of things the agent
could not or did not check itself, which the owner works through while playing, with the answers going back to the
agent.

### 5.2 Checklist

`editor.playtest { action: "propose" | "state" | "answer" | "close" | "save_as_test", ... }` [NEW]:

- `propose` (play): `{ title, items: [{ text, kind: "manual" | "auto", expect? }] }`, 1–32 items, text ≤ 512 bytes.
  `kind: "auto"` items carry a `play.expect` predicate [REG syntax]; the editor evaluates them while Play runs and marks
  them passed or failed itself. Opens the **Playtest** panel [NEW] and raises Agent-panel attention [REG].
- The owner presses Play; the panel stays visible over the play session (docked, not modal) and lists each item with
  **Works**, **Broken**, and a note field (≤ 1024 bytes). The owner may attach the current frame (**Attach screenshot**,
  written under `.regia/playtest/`).
- `answer` is owner-only (the panel uses it in-process); `state` (read) returns `{ id, title, items: [{ text, kind,
  status: "open" | "works" | "broken" | "passed" | "failed", note?, screenshot?, frame? }], closed }`.
- `close` (owner) ends the checklist. A hosted child that accepts `playtest_result` receives
  `{"kind":"playtest_result","id":…,"items":[…]}` at close; other clients poll `state`.
- `save_as_test` (edit_scene) writes the `auto` items as a `.functest.ron` [REG format, no change] under
  `tests/functional/`, so a check the agent wrote once keeps running in `regia test`.

**Self-play stays the agent's own.** An agent that plays the game itself uses `play.*` [REG]; this spec adds a recipe
page, not a new mechanism: build, play, inject input, `wait_until`, `expect`, screenshot, fix, repeat, then propose a
checklist for what needs a human (feel, fun, readability). The recipe states the honest limit: an agent's own play
checks what it can measure, not whether the game is fun.

**The three choices after a change.** The hosted panel shows, after a turn that changed the scene or code and when
the child accepts `playtest_offer`: **Give me a checklist**, **Test it yourself**, **Skip**. The choice is sent as
`{"kind":"playtest_choice","choice":"checklist"|"self"|"skip"}`; the panel never plays by itself.

### 5.3 Data and format impact

Checklists are editor-local state in `.regia/playtest/<id>.json` (`format_version: 1`), kept for the newest 32; not a
content format. `save_as_test` writes the existing `.functest.ron` format unchanged.

### 5.4 Tests and acceptance

- A fixture proposes a checklist with one manual and one auto item (`expect` an entity exists); Play; the auto item
  turns `passed` without input; the panel's **Broken** on the manual item plus a note reaches `state`; `close` sends
  `playtest_result` to an accepting child.
- `save_as_test` writes a `.functest.ron` that `functest.run` passes.
- A hosted caller's `answer` refuses `session_owner_only`.
- Keyboard and parity entries for **Works**, **Broken**, note, **Attach screenshot**, **Close**.
- Agent-protocol check: the sample game's template, an agent script that proposes a checklist with one auto item and
  reads `state` until `passed`.
- Errors: `playtest_bad_items`, `playtest_not_found`, `playtest_closed`, `playtest_no_auto_items`.

### 5.5 Pages and effort

New `book/agents/playtest.md` (checklists and the self-play recipe); `book/user-guide/editor-guide/playtest.md`.
Effort: one editor work item, about 1.5 to 2 calendar days, driven by Play-session tests (each runs a play world) and the
panel's two-pass egui frame tests.

## 6. Tuning panels [NEW]

### 6.1 What exists [REG]

Code-free editor panels: utility panels (`.editorpanel.ron` + `.ui.ron` + a logic-graph or Lua driver, ADR-8189,
`book/agents/utility-panels.md`) already cover small agent- or user-built tools that repeat a task. The inspector
edits the play world during Play (`specs/19` § 4) and `editor.keep_simulation_changes` copies chosen entities back
[REG]; Lua script-component props have typed widgets with `min`/`max`/`step` (`specs/84` § 14); the Console Variables
panel holds untyped, unsaved strings. What is missing is a **saved set of a few live controls bound to game values
across entities**, for tuning feel during Play without hunting through the outliner.

### 6.2 The `.tuning.ron` asset

```ron
(
    version: 1,
    title: "Jump feel",
    controls: [
        (label: "Jump speed", target: Field(entity: "8b1d…guid", component: "regia_framework::CharacterMovement",
            path: "jump_velocity"), widget: Slider(min: 2.0, max: 12.0, step: 0.1)),
        (label: "Air control", target: LuaProp(entity: "8b1d…guid", component: "player", prop: "air_control"),
            widget: Slider(min: 0.0, max: 1.0, step: 0.01)),
        (label: "Coin glow", target: LuaProp(entity: "…", component: "coin", prop: "glow"), widget: Color),
        (label: "Debug draw", target: Setting(key: "debug.draw_colliders"), widget: Toggle),
    ],
)
```

- `target`: `Field` (a reflected component field by entity guid, type path and field path), `LuaProp` (a script-
  component prop [REG]), or `Setting` (a project setting key the settings registry already exposes). Entities are
  named by guid so the asset survives renames.
- `widget`: `Slider(min, max, step)`, `Drag(speed)`, `Toggle`, `Color`, `Choice([...])` for enums. The widget must fit
  the target's reflected type; a mismatch is a load error naming the control.
- Lives under `assets/` like any asset, opens from the content browser or **Window ▸ Tuning** [NEW].

### 6.3 Behavior

- **In Edit**, a change is an ordinary inspector-equivalent edit: one undo entry per drag gesture [REG gesture rule].
- **In Play**, a change edits the play world, as the inspector does [REG]. The panel shows a dot on every control whose
  play value differs from the edit value, and **Keep tuned values** [NEW] copies exactly those fields back to the edit
  world as one undo entry (built on the keep-simulation-changes copy path, restricted to the listed fields, never
  whole components). Stopping Play without keeping discards them [REG rule].
- **Agents build them.** `editor.tuning { action: "list" | "open" | "state" | "set" | "keep" | "create" |
  "add_control" | "remove_control" }` [NEW]: `create`/`add_control`/`remove_control` (assets) write the asset;
  `set` (edit_scene in Edit, play in Play) sets one control's value; `state` (read) returns each control's edit and play
  values; `keep` (edit_scene) is the button. An agent that adds a tuning panel tells the owner which values it exposed
  and why (guide rule).

### 6.4 Data and format impact

`.tuning.ron` v1 is a **new content format**: `docs/formats/tuning-ron.md`, an entry in `specs/12` § 4a ("frozen on
merge"), fuzz corpus and hashes (a new format fails `fuzz_targets` without them), `regia upgrade-project` knows v1.
Any later change needs a version bump and a migrator.

### 6.5 Tests and acceptance

- Load/save round trip; type-mismatch and unknown-guid errors name the control.
- Play the third-person template, set "Jump speed" with `editor.tuning set`, `play.inject_input` a jump,
  `play.expect` the peak height grows; Stop without keep → edit value unchanged; with keep → changed, one undo entry.
- Keyboard and parity entries for each widget kind and **Keep tuned values**.
- Agent-protocol check: an agent script creates a panel with two controls, opens it, plays, sets, keeps.
- Errors: `tuning_bad_target`, `tuning_type_mismatch`, `tuning_entity_missing`, `tuning_not_playing` (play-only set),
  `tuning_nothing_to_keep`.

### 6.6 Pages and effort

New `book/agents/tuning-panels.md`, `book/user-guide/editor-guide/tuning-panels.md`, `docs/formats/tuning-ron.md`.
Effort: one editor work item, about 2 calendar days, driven by the new format's fuzz corpus and the Play-session tests.

## 7. Agent presence in the viewport [NEW]

### 7.1 What exists [REG]

The Activity panel lists agent edits with **Select entity N** (`editor.activity {source: "agent"}`); `editor.select`,
`editor.focus` and `agent.open_in_editor` show things to the human; co-editing presence paints remote cameras and
selection silhouettes (`crates/regia_editor/src/collab/indicators.rs`, ADR-7842) and `editor.collab_jump` copies a
participant's view once (`book/agents/collaboration.md`). The agent itself never appears in the viewport, the entities
it changed are not highlighted there, and nothing follows anyone.

### 7.2 Agent focus

`editor.agent_focus { entity? | position?, radius?, note? }` [NEW] (read: it changes only view state): marks where
the agent is working. The viewport draws a labeled marker with the agent's configured name and the note (≤ 128
bytes), using the collaborator indicator painter [REG] with its own theme color token `agent_presence` [NEW]. The
marker fades after 30 s without a new call; an `editor.*` mutating call on an entity moves the marker there
automatically. It is view state only: it is not sent to collaborators and never leaves the machine.

### 7.3 Changed-entity highlight

Viewport **Show ▸ Agent changes** [NEW] (default on while a hosted session runs): entities touched by the current
turn (§ 2.3) get an outline in `agent_presence`; entities touched earlier in the session get a fainter outline; the
Activity panel and the outliner get a matching dot. The set comes from the audit's `touched` list and the turn tags
[REG data + § 2]. `editor.agent_changes_highlight { session?, scope: "turn" | "session" | "off" }` [NEW] sets it;
A new screenshot overlay `agent_changes` [NEW] (beside the existing collider, light-radius, bounds and grid overlays of `seeing.screenshot` [REG]) draws the same outlines, so an agent can verify what a human sees.

### 7.4 Follow

**Follow** [NEW] on a collaborator row and on the agent's marker: the active viewport keeps copying that participant's
camera (collaborators) or framing the agent's focus (agent) until the user moves the camera, presses Esc, or picks
**Stop following**. `editor.collab_follow { participant | agent: true | stop: true }` [NEW]. Following a collaborator
uses the presence packets already received [REG]; no new network message.

### 7.5 Data and format impact

None: view state only. The theme gains one token; theme files without it fall back to the accent color (`.theme.ron`
tolerates missing tokens [REG behavior to confirm in the lane; if not, the token defaults in code and the format is
untouched]).

### 7.6 Tests and acceptance

- A fixture child spawns and moves an entity; a screenshot with the overlay shows the outline (golden image on a card
  host, blessed with the reason); `agent_changes_highlight scope: off` removes it.
- `agent_focus` on an entity, then Follow: the viewport frames it; a mouse drag stops following.
- `collab_follow` over the two-editor loopback test used by `collaboration.md` keeps copying the host's camera for
  10 updates, then stops on Esc.
- Parity entries for **Show ▸ Agent changes**, **Follow**, **Stop following**.
- Errors: `focus_bad_target`, `follow_unknown_participant`.

### 7.7 Pages and effort

Extend `book/agents/collaboration.md` (follow) and `book/agents/agent-panel.md` (presence); new
`book/agents/agent-presence.md`. Effort: one editor work item, about 1.5 to 2 calendar days, driven by the golden image and
the two-process collaboration test.

## 8. Memory-based mobile tier ceiling [NEW]

### 8.1 What exists [REG]

Mobile Low already turns off SSAO, bloom, SSR, motion blur, depth of field, volumetric fog, lens effects and contact
shadows (`RenderProfile::from_preset`, `crates/regia_render/src/profile.rs`, the `MobileLow` row); Android picks a tier
by GPU name (`crates/regia_render/src/quality/gpu_tiers.ron`, fallback `android: MobileHigh`); `OsInfo.total_ram_bytes`
is filled on Android, iOS, macOS, Linux and Windows (`crates/regia_platform/src/platform/*.rs`); low-memory OS signals
arrive as `LifecycleEvent::LowMemory` and trim renderer and streaming caches (`specs/11`, `frame.rs` `trim_memory`).
`specs/140` § 8.2 already specifies a RAM-aware iOS choice, not built.

### 8.2 The gap

A phone with a strong GPU and little RAM gets Mobile High, and a run of low-memory warnings changes nothing the user
can see or that a game or agent can read.

### 8.3 Ceiling and reporting

- `quality::detect` [REG] gains a RAM input (`AdapterProfile.total_ram_mib` [NEW], filled from `OsInfo`) and a
  ceiling rule after the table match: on Android and iOS, **≤ 4 GiB** (4 096 MiB minus 5 % for reporting slack) caps
  the tier at Mobile Low; the detection's `rule` reads `ram_ceiling` and its note names the RAM. This folds the
  `specs/140` iOS rule into one shared function; that spec's thresholds stay authoritative for iOS.
- `quality.get_detected` [REG] reports `ram_mib` and `ceiling: Option<rule>` [NEW keys].
- `memory.report` [REG] gains `low_memory_events: { count, last_unix_ms }` [NEW] so agents and the game see warnings.
- **Opt-in step down.** A project setting `render.low_memory_step_down` [NEW] (default off): three `LowMemory` events
  within 60 s lower the render profile one tier for the rest of the run and log once. Off by default because a tier
  change mid-run costs pipeline compiles; the setting exists for games that prefer a hitch to an OS kill.
- Users and games may still override the tier [REG]; the ceiling only changes the detected default.

### 8.4 Tests and acceptance

- Unit: `detect` with a Mobile High GPU row and `total_ram_mib` 3 800 → Mobile Low, rule `ram_ceiling`; 7 800 → Mobile
  High; desktop adapters unaffected at any RAM.
- Step-down: three synthetic `LowMemory` events with the setting on lower one tier; off, nothing changes.
- Device run on the test Pixel 9 Pro (never the daily driver): `quality.get_detected` reports real RAM and no ceiling;
  `am send-trim-memory <pkg> RUNNING_CRITICAL` three times increments `low_memory_events` (and steps down with the
  setting on). A ≤ 4 GiB device is not in the build machines; the ceiling is covered by the unit test and listed as such.
- iOS: Simulator `quality.get_detected` reports `ram_mib` (Mac check owed).
- Errors: none new.

### 8.5 Pages and effort

Extend `book/agents/render-profile.md` (detection) and `book/user-guide/android.md` (memory). Effort: one runtime lane, about
1 calendar day plus a device slot for the Pixel run and the Mac check; driven by the four-target builds.

## 9. AI usage display for user-supplied back ends [NEW]

### 9.1 What exists [REG]

Regia ships no model, account or endpoint; hosted agents and the model-driven asset provider are user-configured
executables and tools (`agent-panel.md`, `specs/138`). Nothing reports what they cost.

### 9.2 Reporting, never billing

Regia does not meter, price or bill anything and never contacts a provider. It **displays** what a user-configured
back end reports:

- Hosted child line `{"kind":"usage","input_tokens"?,"output_tokens"?,"cost"?:{"amount":"0.042","currency":"USD"},
  "note"?}` [NEW]: fields optional, `amount` a decimal string (≤ 24 bytes), `currency` a 3-letter code. The panel shows
  per-session and per-day totals per currency and per unit, labeled "reported by <agent name>".
- Model-driven asset provider (`specs/138`): the provider method may answer an optional `estimate: { amount, currency,
  note }` to a new `quote` call made before `start` [NEW]; the review shows "The provider estimates …" and **Start**
  needs the user's press after an estimate is shown. Providers without `quote` behave as today.
- **Soft budget.** Preference `agents.session_budget` [NEW] (owner-only, per currency, default unset): when a session's
  reported cost reaches it, the editor closes that session's mutation gate (as a pending plan does [REG]) and raises
  attention with **Continue** or **Stop**. It cannot stop the child's own spending outside the protocol, and the page
  says so plainly.
- `editor.agent_sessions` snapshots gain `usage: { input_tokens, output_tokens, cost: [{amount, currency}] }`
  [NEW]. Usage is stored in the session history file as `usage` rows (optional rows; § 2.6 rule).

### 9.3 Tests and acceptance

- A fixture child prints three `usage` lines; the snapshot sums them exactly (decimal, no float); a malformed `usage`
  line stops the session as for any recognized kind [REG rule].
- Budget reached closes the gate: the next `editor.spawn` from the child returns `session_budget_reached`; **Continue**
  (owner) reopens it.
- `quote` before `start` in the asset workflow shows the estimate; a provider without `quote` starts as before.
- Errors: `session_bad_usage`, `session_budget_reached`, `generative_quote_failed`.

### 9.4 Pages and effort

Extend `book/agents/agent-panel.md` ("Usage and budget") and the model-driven asset page. Effort: one editor work item,
about 1 calendar day, driven by the fixture-child tests.

## 10. Diagnostics push (small, from existing gaps) [NEW]

`specs/23` § 3.7 promises MCP resource subscriptions for log and event streams; `regia mcp` does not implement
subscriptions today, and `agent.hot_reload` reports a failed build as a `detail` string while `agent.build_game`
returns structured diagnostics [REG gap]. This change: (1) implements `resources/subscribe` for `regia://logs/recent` and
an `regia://diagnostics/latest` resource [NEW] in `regia mcp`, notifying on new error-level records (debounced 1 s);
(2) gives `agent.hot_reload` the `diagnostics` array `agent.build_game` already returns; (3) sends hosted children that
accept `diagnostics` a `{"kind":"diagnostics","errors":N,"first":{…}}` line after a failed build, hot reload or a Lua
error, so an agent fixes errors without polling. Tests: an MCP client fixture subscribes and receives one notification
per burst; a broken game edit's hot reload returns file/line diagnostics. Pages: `book/agents/code.md`,
`book/agents/mcp.md`. Effort: about 1 calendar day, driven by the `regia_cli` MCP tests and one game build.

## 11. Lanes, by value

| # | Lane | Section | Crates | Effort (calendar) | Why this order |
|---|---|---|---|---|---|
| 1 | `agentflow-turns-markers` | § 2 | `regia_editor`, `regia_agent` | 1.5–2 days | The safety net that makes Act mode comfortable: undo a whole turn, retry, named points across documents |
| 2 | `agentflow-brief` | § 3 | `regia_agent`, `regia_cli`, `regia_templates`, `regia_editor` | 1 day | Cheapest change with the widest effect: every session starts from the game's own rules |
| 3 | `agentflow-staged-preview` | § 4 | `regia_editor` | 1–1.5 days | Turns Propose from "trust the summary" into "see the result" |
| 4 | `agentflow-playtest` | § 5 | `regia_editor`, `regia_framework` (expect reuse) | 1.5–2 days | Closes the loop between the agent's change and the human's play |
| 5 | `agentflow-tuning` | § 6 | `regia_editor`, `regia_asset`, `regia_scene` | 2 days | New format; high value for feel work, but needs § 2 authors for its undo labels |
| 6 | `agentflow-presence` | § 7 | `regia_editor` | 1.5–2 days | Uses § 2 turn tags; follow also serves co-editing |
| 7 | `agentflow-mobile-ram` | § 8 | `regia_render`, `regia_platform` | 1 day + device slot | Small runtime fix for low-RAM phones; independent of the rest |
| 8 | `agentflow-usage` | § 9 | `regia_editor` | 1 day | Display only; matters once users bring paid back ends |
| 9 | `agentflow-diag-push` | § 10 | `regia_cli`, `regia_agent` | 1 day | Closes a promise in `specs/23`; low risk |

Dependencies: 5 and 6 build on 1 (turn tags, authors); 3 benefits from 1 (preview screenshot in the turn) but does not
need it. 2, 7, 8 and 9 are independent and can run in parallel with 1. Lanes 1, 3, 4, 5 and 6 all touch
`agent_sessions.rs` and the Agent panel: run them one after another or give each a disjoint module (new files with
one hook line each) to keep the merges clean.

## 12. Not taken

Recorded in ADR-16384 with reasons: a browser-hosted editor; metered credits and an org-wide balance; a typed Lua
dialect as a second script backend; shared assistant conversations across collaborators; hosted publishing with
public/unlisted/private visibility; the rule that objects added during Play survive Stop; auto-importing suggested
assets without a question; one-click restore that reverts every collaborator.
