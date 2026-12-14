# Input conflict choices and home-row shift

ADR-11295. These extend existing methods; no format version changes.

Start a capture with `input.rebind {"context":"Gameplay","action":"Jump","slot":"keyboard_mouse","confirm_conflicts":true}`. Feed physical inputs with `play.inject_input`. A conflict leaves bindings and the overrides file untouched. `input.rebind_state.planned` returns `context`, `action`, proposed `input`, `conflicts` and `can_swap`.

Resolve with `input.rebind {"choice":"swap"}`, `{"choice":"replace"}` or `{"choice":"cancel"}`. Swap exchanges two unambiguous single sources of actions of the same kind, retaining each action's tuning/triggers. Compound/chord/multiple conflicts refuse swap. Replace removes each conflicting binding (an entire composite when it overlaps), preserving other bindings/devices. Cancel writes nothing. Stale context/action/policy snapshots refuse application. A new capture discards the old proposal. `input.rebind_cancel` also cancels a proposal. Direct captures default to the historical immediate application unless `confirm_conflicts` is true.

Allow a symmetric overlap pair for this host session with `input.rebind {"context":"Gameplay","allow_overlap":["Use","Interact"]}`. Hosts can install `BindPolicy` in Rust. Exceptions are not player settings and are not saved. Both capture conflicts and state/UI conflict labels honor them; `input.rebind_state.allowed_overlaps` lists the pairs.

Reset a group with `input.rebind_reset {"context":"Gameplay","actions":["Move","Jump"]}`. The whole list is validated before any change; other actions/contexts remain unchanged. Reset may restore a legitimate project-default overlap.

`input.rebind {"context":"Gameplay","shift":"right","actions":["Move"]}` shifts physical letter-block columns, for example WASD to ESDF; `left` reverses it. Key composites and generated chord helpers shift; mouse/gamepad and keys outside the letter block remain unchanged. Row-edge keys refuse the entire operation (`rebind_shift_edge`), and so does a key that would land on a key still bound to an action outside the group (`rebind_shift_clash`); an overlap that already existed before the shift does not refuse it. A refusal changes nothing. This changes bindings, not text layout. The Project Settings shift buttons leave an action in place when its key is at the row edge or when it would land on a key a kept action holds, and repeat that along the row, so they never write two actions onto one key.

The runtime `RebindPanel` exposes `rebind.<context>.swap`, `.replace`, `.cancel`, `.reset_group`, `.shift_right`, `.shift_left`. Its action list defines the group (empty means all displayed actions). Captures stage conflicts automatically. Project Settings offers a replacement preview and these choices, plus context shift controls. `editor.project_input_edit` accepts `resolve_binding` with `context`, `action`, source RON `input`, `choice` and exact file-text `snapshot` (read `input.snapshot` from `editor.project_settings_get`); `shift_home_row` accepts `context`, `actions` and boolean `right`. Writes use the existing undo stack.

Errors in `data.code`: `input_not_installed`, `rebind_unknown_context`, `rebind_unknown_action`, `rebind_bad_plan`, `rebind_stale_plan`, `rebind_swap_ambiguous`, `rebind_shift_clash`, `rebind_shift_edge`, `rebind_not_pending`, `rebind_no_default`. Existing capture and persistence errors remain in [Input rebinding](input-rebind.md). Persistence failure leaves session changes applied and reports `persist_error`; it never silently claims a save. A conflicting capture that cannot be staged (for example, the action stopped being declared) changes nothing and reports its code in `plan_error` from `input.rebind_state`, never in `persist_error`; the next staged capture or start clears it.

Tests: `regia_input --test planned_bind`, `regia_ui --test rebind_panel`, `regia_agent --lib input_rebind`, `regia_editor --lib planned_replacement`.

`play.wait_until` and `play.expect` accept `resource: "InputRebind"` with paths such as `planned.can_swap` and `planned.action`; this snapshot is the same state returned by `input.rebind_state`. The protocol integration test `regia_agent --test input_audio_protocol` drives a real raw key, waits for the proposal, resolves it and checks the result.

For a captured conflict on Jump, wait for the proposal with:

```json
{"condition":{"resource":"InputRebind","path":"planned.action","op":"eq","value":"Jump"}}
```

Pass that object to `play.wait_until`; read `can_swap` before choosing Swap. A reset in the proposal's context cancels it. The panel disables choices while idle and disables an ambiguous Swap. Feedback is `rebind.<context>.operation_status` without profiles, or the existing `.profile_status` with profiles.
