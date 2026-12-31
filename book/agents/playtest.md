# Playtest checklists

`editor.playtest` is one method. The schema permission is Read, so a hosted session is not staged for it. The handler then checks the action:

| action | Who may call it |
|---|---|
| `propose` | Needs the play permission. A hosted caller is checked on its tool scope. |
| `state` | Read. |
| `answer` | In-process only. A hosted caller gets `session_owner_only`. |
| `close` | In-process only. A hosted caller gets `session_owner_only`. |
| `save_as_test` | Needs the edit_scene permission. |

Parameters:

- `action` (string, required): `propose`, `state`, `answer`, `close`, or `save_as_test`.
- `title` (string): for `propose`, 1 to 512 bytes.
- `items` (array): for `propose`, 1 to 32 objects. Each object has `text` (at most 512 bytes) and `kind` (`manual` or `auto`). An auto item also has `expect`, a `play.expect` object. The grammar has no "entity exists" atom; a field comparison on a component the entity must have is the existence check (`{"entity":{"name":"Beacon"},"component":"Transform","path":"translation.x","op":"eq","value":0.0}`).
- `id` (string): checklist id `pt-N`. `state` without `id` returns the newest open checklist, or the newest if every checklist is closed.
- `index` (integer): for `answer`, the zero-based item index. `answer` applies to a manual item.
- `status` (string): for `answer`, `works` or `broken`. `passed` and `failed` are set by the editor, not by `answer`.
- `note` (string): for `answer`, at most 1024 bytes. An empty note clears the stored note. Omitting `note` leaves it unchanged.
- `screenshot` (boolean): for `answer`, `true` copies [`PlaytestFramePng`] into `.regia/playtest/<id>-<index>.png` and records `screenshot` and `frame` on that manual item. There is no frame buffer when the resource is missing or empty (`playtest_no_frame`).

`propose`, `state`, `answer`, and `close` return `{id, title, items, closed}`. Each item is `{text, kind, status, note?, screenshot?, frame?}`. `status` is `open`, `works`, `broken`, `passed`, or `failed`. The public result omits `expect`. `save_as_test` returns `{path, id}` with `path` relative to the project and using `/`.

Checklists are editor-local JSON at `.regia/playtest/<id>.json` (`format_version` 1). The newest 32 are kept. This is not a content format. Auto items are judged once, on the first Play frame where they are still `open` and the session mode is playing. A hold becomes `passed`. A miss, a broken condition, or a play world with no type registry becomes `failed`. Before Play they stay `open`.

`save_as_test` writes `tests/functional/<id>.functest.ron` in the existing functional-test script format (one step, the auto items as `expect` clauses, no injected actions). It refuses a closed checklist and a checklist with no auto item. `regia test` then runs that file with the ordinary functional-test runner.

## What the agent can check itself

Self-play is the existing play methods, not a second mechanism:

1. `editor.play` starts Play.
2. `play.inject_input` drives the controls.
3. `play.wait_until` waits for a `play.expect` condition.
4. `play.expect` checks a condition on one frame.
5. `seeing.screenshot` captures what the running view shows.
6. Fix what failed, then repeat.

After a turn that changed the scene or the running code, a child that listed `playtest_offer` in its accepts line can be asked which of three choices to take. The panel shows Give me a checklist, Test it yourself, and Skip. The choice is sent as `{"kind":"playtest_choice","choice":"checklist"|"self"|"skip"}`. The panel does not start Play.

An agent's play checks what it can measure. It does not decide whether the game is fun. Feel, fun, and readability stay manual checklist items.

## Accepts

The child line protocol stays version 1. The editor sends `playtest_result` and `playtest_choice` only to a child that announced them:

```json
{"kind":"accepts","kinds":["playtest_result","playtest_offer"]}
```

`kinds` holds 0 to 32 names. Each name is non-empty, at most 32 bytes, and ASCII letters, digits, or `_`. The object has exactly the keys `kind` and `kinds`. An accepts line with any other shape stops the session. Names this editor does not use are stored and ignored. On `close`, a child that accepted `playtest_result` receives `{"kind":"playtest_result","id":"…","items":[…]}` (the same item objects as `state`). Other clients poll `state`.

## Errors

| Code | When |
|---|---|
| `playtest_bad_action` | `action` is missing or not one of the five names. |
| `playtest_bad_items` | `title`, `items`, `id`, `index`, `status`, `note`, `screenshot`, or `expect` is the wrong shape, or `answer` targets an auto item. |
| `playtest_not_found` | No checklist has that `id`, or `state` when none exist. |
| `playtest_closed` | `answer`, `close`, or `save_as_test` on a checklist that is already closed. |
| `playtest_no_auto_items` | `save_as_test` when every item is manual. |
| `playtest_no_frame` | `screenshot` is true and no `PlaytestFramePng` bytes are stored. |
| `playtest_no_project` | `propose`, `save_as_test`, or a screenshot with no project root. |
| `playtest_io` | A checklist, screenshot, or script file could not be written or read. |
| `locked_by_other` | Someone else holds the git LFS lock of the file to write. The file is not touched. |
| `session_owner_only` | A hosted caller used `answer` or `close`. |
| `tool_scope_denied` | A hosted caller's tool scope lacks play (for `propose`) or edit_scene (for `save_as_test`). |
| `F0012` | An in-process profile lacks the permission that action needs. |

## Example calls

Propose one manual item and one auto item, then read state until the auto item passes during Play. Mark the manual item, save the auto item as a functional test, and close:

```json
editor.playtest {"action":"propose","title":"Door","items":[{"text":"The label is readable","kind":"manual"},{"text":"The beacon is in the scene","kind":"auto","expect":{"entity":{"name":"Beacon"},"component":"Transform","path":"translation.x","op":"eq","value":0.0}}]}
editor.playtest {"action":"state","id":"pt-1"}
editor.playtest {"action":"answer","id":"pt-1","index":0,"status":"broken","note":"The label is too small"}
editor.playtest {"action":"save_as_test","id":"pt-1"}
editor.playtest {"action":"close","id":"pt-1"}
```
