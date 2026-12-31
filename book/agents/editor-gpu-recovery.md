# The editor after a lost GPU device

A driver reset, a driver update, an unplugged eGPU or a suspend can take the GPU device away while
the editor runs. The editor saves first and restarts second (ADR-16809):

1. Every document with unsaved changes is written into a new recovery folder. The originals are not
   opened for writing. One document that cannot be written does not stop the others.
2. The editor starts again as a new process on the same graphics backend. The loss is not a failed
   start: it does not count towards safe mode and does not move the start-up to another backend.
3. A second loss within two minutes of that start ends the editor instead, after the same save. A
   loss later than that restarts it again.

A renderer panic is treated the same way when the device was lost, because a renderer that keeps
using a lost device often panics before the driver reports the loss. Any other panic is a bug and
ends the editor as before.

A one-shot render (`--headless --render-job`) has no document to keep: a lost device ends it with exit code 5 and
`render.code` `device_lost` instead ([path-shot host](path-shot-host.md)).

A game that wants to recreate its device inside the same process uses
[device recovery](device-recovery.md) instead.

## Methods

| Method | Params | Result | Permission |
|---|---|---|---|
| `editor.gpu_recovery` | | `{ last, restarted, backend, pinned_backend, restart_window_ms, root, folders }` | Read |
| `editor.gpu_loss_test` | `kind?`: `loss` (default) or `panic` | `{ scheduled, action }` | Play |

`last` is the newest device loss, or `null`:

| Key | Meaning |
|---|---|
| `at_unix_ms` | When the editor handled it. |
| `reason` | `unknown` or `destroyed` as the driver reported it, or `renderer_panic`. |
| `message` | The driver's or the panic's text. |
| `backend` | The backend the session ran on. |
| `action` | `restart` or `exit`. |
| `folder` | The recovery folder, or `null` when nothing was unsaved. |
| `saved` | The documents in it, as paths relative to the folder. |
| `failed` | The documents that could not be written, each with the cause. |
| `shown` | Whether the editor has told the user. |

`restarted` is true in a session that a device loss started. `pinned_backend` is the backend that
session is held to, `null` in a normal one. `folders` lists the recovery folders of every project,
each as `{ path, event }` with the same event record.

`editor.gpu_loss_test` rehearses a loss on the next frame: `loss` destroys the real device, `panic`
panics inside the renderer. `action` says what the editor will do. Unsaved work goes through the
same save as in a real loss.

## The recovery folder

It is `recovery/<project>-<n>` in the editor's settings folder. A document that belongs to the project keeps
its relative path, so the folder can be compared with the project or copied over it. An untitled
document, and a second version of a file that is already there, goes to `documents/`. `device-loss.json`
holds the event. The editor never deletes a recovery folder.

The editor shows a notice with the folder and an **Open folder** action at the next start. The same
edits are also kept as autosaves, so `editor.recovery_list` offers them in place.

## Following a restart

The connection closes. In headless mode the editor prints one `device_lost` line on its standard
output with the event's keys, then a new `ready` line; the process keeps its standard streams. Wait
for that line, connect again, and open the level again: the restarted editor does not open it by
itself. When the action is `exit`, the `device_lost` line is followed by an `exit` line with
`"cause": "device_lost"`. The status is 0 when every document was saved and 1 when one was not.

## Errors

| Code | Cause |
|---|---|
| `gpu_loss_kind_unknown` | `kind` is neither `loss` nor `panic`. |
| `editor_headless` | The session has no GPU device to lose (a headless editor without an adapter). |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.gpu_loss_test {"kind": "loss"}
editor.gpu_recovery
```
