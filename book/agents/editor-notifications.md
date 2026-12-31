# Editor notification center (agents)

ADR-13107. Code: `regia_editor::notifications`.

The editor and its panels post their messages to one notification center instead of keeping their own
status text. Each message is a notification with a level (`info`, `warning` or `error`), a source (who
posted it, such as `material_editor`, `content_browser`, `asset_watch` or `agent`), its text, a merged
repeat count, an optional progress value and optional action buttons.

## What the user sees

- **Toasts.** A new notification shows a toast in the bottom-right corner, above the status bar. Toasts
  stack newest on top; at most five show at once. A toast closes after 4 s (info), 6 s (warning) or 10 s
  (error). The toast under the pointer does not close. A toast with progress shows a bar and stays
  until its progress ends. Each toast has **Copy** (puts `[level] source: text` on the clipboard), **Dismiss**
  and its action buttons.
- **Repeats merge.** Posting the same level, source and text as a notification already in the history merges
  into that row: its count goes up (the toast shows `×N`), it moves to the top and its toast shows again.
- **Status bar.** The **Notifications: N** button shows the unread count, colored by the worst unread level.
  It opens or closes the history window; opening it marks every notification read.
- **History window.** Every notification of this session, newest first, up to 500 (the oldest drop first).
  The history lasts until the editor closes; it is not saved. **Silence** closes every toast and shows no new
  ones (the history still records every post); **Clear** empties the history.

Panels post through the center: the material, rig, conversation, state tree, behavior tree, utility,
procedural generation, motion-matching database, animation, logic, prefab and GOAP editors, the Content
Browser, Project Settings (including XR settings and the physics layer matrix), the Screenshot dialog,
in-editor and launched-game hot-reload reports, the status bar's own messages, agent-session notices
(as warnings) and asset-watch reload errors (as errors). A panel message without a level gets one from
its words: text naming an error, a failure or something that cannot be done is an error, text naming a
warning is a warning, and anything else is info.

## Methods

| Method | Params | Result |
|---|---|---|
| `editor.notifications` | `level?` (`info`, `warning`, `error`), `source?`, `limit?`, `toasts?` (true: only rows whose toast shows) | `{ silenced, unread, total, history_open, notifications: [{ id, level, source, text, count, progress, actions: [{ id, label }], toast, paused, read }] }`, newest first |
| `editor.notifications_post` | `text`, `level?` (default `info`), `source?` (default `agent`), `progress?` (0..1) | `{ id, count }` |
| `editor.notifications_update` | `id`, `text?`, `level?`, `progress?`, `done?` (true ends the progress; not with `progress`) | the row, as `editor.notifications` lists it |
| `editor.notifications_dismiss` | exactly one of `id` (close that toast), `all: true` (close every toast) or `clear: true` (empty the history) | `{ dismissed, total }` |
| `editor.notifications_silence` | `silenced?`, `history_open?` (no params reads both) | `{ silenced, history_open }` |
| `editor.notifications_action` | `id`, `action` (an `actions[].id`) | `{ triggered }` |

`editor.notifications` is read-only. The other five change only view state: none of them adds an undo step.
`progress` is `null` when the row has no progress bar. `paused` is true while the toast cannot time out: the pointer
is over it or it shows progress. `read` turns true when the history window opens or an action is clicked.

```json
{ "silenced": false, "unread": 1, "total": 2, "history_open": false,
  "notifications": [
    { "id": 2, "level": "error", "source": "material_editor", "text": "Shader failed: line 4",
      "count": 2, "progress": null, "actions": [], "toast": true, "paused": false, "read": false },
    { "id": 1, "level": "info", "source": "content_browser", "text": "Imported 3 files",
      "count": 1, "progress": null, "actions": [], "toast": false, "paused": false, "read": true } ] }
```

A long job from an agent:

```json
{ "method": "editor.notifications_post", "params": { "text": "Baking lightmaps", "progress": 0.0 } }
{ "method": "editor.notifications_update", "params": { "id": 3, "progress": 0.5 } }
{ "method": "editor.notifications_update", "params": { "id": 3, "text": "Lightmaps baked", "done": true } }
```

## From Rust

`regia_editor::notifications::Notifications` is a `World` resource. `post(level, source, text)` (or `info`,
`warning`, `error`) returns a `NotificationId`; `update`, `set_level`, `set_progress`, `add_action`, `dismiss`,
`dismiss_all`, `clear` and `history` work on it. A poster with action buttons reads the clicks with
`take_triggered(source)` once per frame. `regia_editor::notifications::post(world, level, source, text)`
inserts the resource when it is missing.

## Errors

| Code | When |
|---|---|
| `notification_not_found` | `id` names no notification in the history (it was cleared, dropped past 500 or never existed) |
| `notification_action_not_found` | the notification has no action with that id |
| `F0002` (invalid params; a wrong type also sets `data.param` and `data.expected`) | a wrong type, an unknown `level`, an empty `text`, `done` with `progress`, or not exactly one of `id`, `all`, `clear` |

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.notifications
editor.notifications_action {"id": 1.0, "action": "<action>"}
editor.notifications_dismiss
editor.notifications_silence
```

## Assistant suggestions

`editor.notifications_post` accepts an optional `show_me` object. Give it a panel id (`panel`),
an `entity` id, an `asset` path, or a `file` path with an optional `line`. The target opens after
the maker selects **Show me**. Unknown panel ids and ambiguous targets return `F0002`.

```json
{"method":"editor.notifications_post","params":{"text":"Inspect the selection","show_me":{"panel":"inspector"}}}
```

The project's [Agent seat](agent-seat.md) controls suggestion visibility. Off-seat connection
notices have maker-controlled Disconnect and Allow for this session actions; assistant attempts
to activate those actions return `seat_owner_only`.
