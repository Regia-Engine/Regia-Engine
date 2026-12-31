# Agent focus and changes

The agent focus marker, the changes outline and camera follow are view state on this machine. They are not written into a collaboration presence packet and they are not sent to other editors.

## Focus marker

`editor.agent_focus` places a labeled marker in the active viewport. Pass an `entity` that is in the level, or a `position` of three finite numbers `[x, y, z]`. `radius` is metres, from 0 to 1e6 (default 0.5). `note` is at most 128 bytes and must not contain control characters.

The label is the configured agent command's name, or `Agent` when none is set, followed by the note when the note is not empty. The marker uses the theme token `overlay.agent_presence`. A theme file that omits the key keeps the default color.

The marker stays up for 30 seconds after the last focus call or the last automatic move. A mutating `editor.*` call that names an entity moves the marker onto the last of those entities and refreshes that timer. The call's radius and note are kept.

The result is `{ applied: false, name, entity, position, radius, note, visible }`. `applied` is false. The method needs `read`. It does not enter `agent.changes`.

## Changes outline

`editor.agent_changes_highlight` chooses which touched entities are outlined.

| `scope` | What is drawn |
|---|---|
| `turn` | Entities touched during the current turn, in `overlay.agent_presence`. |
| `session` | The current turn, plus earlier turns of that session in the same hue at a lower alpha. |
| `off` | No outline. |

`session` selects a hosted session. Omit it for the open external turn (session 0) or the hosted session that is working. While a turn is open and the scope has not been set, the outline is on for that turn. After the turn closes, an explicit `turn` scope still outlines the latest stored turn of the selected session.

The entity set is the same ids `agent.changes` reports for those calls: a record's `summary.entity`, or a `target` that begins with `entity `. Touches are taken from the activity row (undo targets, audited entity parameters and that change-log entity) while a turn is open.

The result is `{ applied: false, scope, session, turn, entities, earlier }`. `entities` is the current turn. `earlier` is the fainter set (`session` scope only; empty otherwise). The method needs `read` and does not enter `agent.changes`.

Show ▸ Agent changes toggles this outline. It is not a viewport show-flag bit. The Activity panel and the Outliner draw a dot on an outlined entity. The default is on while a turn is open.

`seeing.screenshot` accepts the overlay name `agent_changes` beside `colliders`, `light_radii`, `bounds` and `grid`. It draws a wire box around each published entity that has a transform. An empty or disabled outline draws nothing. A runtime host that never publishes the outline draws nothing. An image golden for that overlay needs release sign-off and is not part of this check.

## Follow

Follow is `editor.collab_follow`. The active viewport keeps framing the agent focus, or keeps copying an accepted collaborator's camera, until you move the camera, press Esc, or pass `stop: true`. Collaborator follow uses the presence packets that already exist. Details and the other collaboration methods are in [Editor collaboration presence](collaboration.md).

Show ▸ Follow frames the agent marker. A collaborator row's Follow button follows that person. Stop following is in the Show menu and in the Collaboration window while follow is on.

## Errors

| Code | Meaning and recovery |
|---|---|
| `focus_bad_target` | Pass an entity that is in the level, or a position of three finite numbers. `radius` is a finite number from 0 to 1e6. `note` is at most 128 bytes with no control characters. |
| `highlight_bad_scope` | `scope` is `turn`, `session` or `off`. `session`, when set, is an integer. |
| `follow_unknown_participant` | That id is not a current accepted remote participant. Refresh the list. |
| `follow_bad_params` | Pass exactly one of `participant`, `agent` or `stop`. Set a focus with `editor.agent_focus` before `agent: true`. |

## Example calls

```json
editor.agent_focus {"entity": 1, "radius": 0.5, "note": "crate"}
editor.agent_focus {"position": [4.0, 2.0, 1.0], "radius": 1.0}
```

```json
editor.agent_changes_highlight {"scope": "turn"}
editor.agent_changes_highlight {"scope": "session"}
editor.agent_changes_highlight {"scope": "off"}
```

```json
editor.collab_follow {"agent": true}
editor.collab_follow {"participant": 1}
editor.collab_follow {"stop": true}
```
