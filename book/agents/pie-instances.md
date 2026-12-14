# Play-in-editor instances: per-instance settings, output and console (agents)

A multiplayer play-in-editor session with separate processes runs one process per instance: the dedicated server
(in dedicated mode) and one per client. These methods give each instance its own launch settings, read each
instance's output on its own, and send one console line to every instance at once (ADR-13432). Configure and start
the session with [the multiplayer play methods](pie-net.md).

In the editor, the **Net** panel's **Instances** section has one row per instance, and the **Output** section under
the process list has one tab per instance plus **All**, with a console line and **Send to all** below.

## Per-instance settings

`editor.pie_instances` lists one row per instance of the configured session: the server first in dedicated mode,
then each client in index order.

```json
{}
→ { "mode": "dedicated", "clients": 2, "file": "/work/game/.regia/pie_instances.ron", "error": null,
    "instances": [
      { "instance": "server", "label": "[server]", "extra_args": ["--name", "pie-tinted"], "tags": ["host"],
        "window_size": null, "window_pos": null, "gamepad": "any", "audio_device": "", "fixed_fps": null,
        "debug_tint": [255, 0, 0, 255] },
      { "instance": 0, "label": "[client 0]", "extra_args": [], "tags": [], "window_size": null,
        "window_pos": null, "gamepad": "any", "audio_device": "", "fixed_fps": null, "debug_tint": null },
      { "instance": 1, "label": "[client 1]", "extra_args": [], "tags": ["blue", "bot"],
        "window_size": [800, 600], "window_pos": [10, 20], "gamepad": 1, "audio_device": "off",
        "fixed_fps": 30, "debug_tint": null } ] }
```

`editor.pie_instance_set` changes one row. Only the fields given change, `null` clears an optional field, and
`reset: true` starts from the default row first. The row is saved at once.

```json
{ "instance": 1, "tags": ["blue", "bot"], "window_size": [800, 600], "fixed_fps": 30 }
→ { "instance": { "instance": 1, "label": "[client 1]", "extra_args": [], "tags": ["blue", "bot"],
                  "window_size": [800, 600], "window_pos": null, "gamepad": "any", "audio_device": "",
                  "fixed_fps": 30, "debug_tint": null },
    "saved": true, "file": "/work/game/.regia/pie_instances.ron", "error": null, "server_used": true }
```

| Field | Value | How the instance receives it |
|---|---|---|
| `extra_args` | Up to 32 strings, 256 bytes each | Appended to its command line, one argument each |
| `tags` | Up to 32 labels, no comma, no outer spaces | `REGIA_PIE_TAGS`, comma-joined |
| `window_size` | `[width, height]`, 64 to 16384 each | `REGIA_WINDOW_SIZE` as `WxH`; a windowed client opens at that logical size |
| `window_pos` | `[x, y]`, -32768 to 32768 each | `REGIA_WINDOW_POS` as `x,y` |
| `gamepad` | `"any"` (default), `"none"` or a pad index 0 to 15 | `REGIA_GAMEPAD` (not set for `"any"`) |
| `audio_device` | Empty (default), `"off"` or a device name | `"off"` turns audio off; a name turns client audio on and sets `REGIA_AUDIO_DEVICE` |
| `fixed_fps` | 1 to 1000 | `REGIA_FIXED_FPS`; a client caps its frame rate there |
| `debug_tint` | Server only: `[r, g, b, a]`, 0 to 255 | `REGIA_DEBUG_TINT` as `r,g,b,a` |

The settings apply at the next start with separate processes. Popping a separate-process client out of its
editor Game tab restarts it with the row captured at the session start. The dedicated server is also started with `--console`, so it reads console commands
from its standard input, and clients get `REGIA_PIE_CONSOLE=1`.

The rows are per-user view state, saved in `.regia/pie_instances.ron` under the project (`format_version` 1). They
are never on the undo stack. When the file cannot be read, or has another version, `error` says why and the editor
never overwrites it; fix or remove the file to save again. A client row past the configured client count is kept
for when the count grows. The server row only applies in dedicated mode (`server_used`).

## Per-instance output

`editor.pie_instance_log` reads one instance's output: `"server"`, a client index, or `"all"` (the default; every
line in arrival order, each prefixed with its label). Lines are numbered from the session start. Each instance keeps
its last 2000 lines (`capacity`); `first` is the oldest line number still kept, `total` the number written. With no
`from`, the last `limit` lines come back (default 200, at most 2000).

```json
{ "instance": 0, "limit": 3 }
→ { "instance": 0, "label": "[client 0]", "running": true, "first": 0, "total": 4, "from": 1,
    "lines": ["client0 instance args [] tags - size - pos - gamepad - audio off fps - tint -",
              "client0 state connecting", "client0 state in_game"],
    "capacity": 2000 }
```

The combined `"all"` log keeps the last 4000 lines and reports `running` while any child is alive.
Each instance has a log and output tab from the moment its process starts, including before its first line.
The output stays readable after the session stops (`running` is then `false`) and is cleared at the next start.

## Console broadcast

`editor.pie_console_broadcast` sends one console line to every running instance at once. The dedicated server runs
it as a server console command (`status`, `kick`, …); each client receives it on its console input and the game
logs it as `console <line>`. The editor never waits on an instance: each has its own writer.

```json
{ "line": "status" }
→ { "line": "status", "reached": ["[server]", "[client 0]", "[client 1]"], "failed": [] }
```

`failed` lists running instances whose input was already closed.

## Error codes

| Code | Meaning |
|---|---|
| `pie_instance_unknown` | `instance` is missing, or is not `"server"` or a client index below the configured client count |
| `pie_instance_field` | A field has the wrong type or is out of range (see the field table) |
| `pie_instance_server_only` | `debug_tint` was set on a client |
| `pie_instance_no_log` | That instance has not been started in this session |
| `pie_broadcast_empty` | The console line is empty or contains a line break |
| `pie_broadcast_no_instances` | No separate-process instance runs |

## Known issues

- The window position, gamepad routing, named audio device and the server's debug draw tint reach each instance's
  environment, but the game runtime does not apply them yet. The window size and fixed frame rate are applied by
  windowed clients.
- The fixed frame rate is a cap: a client that cannot keep up runs slower.
- In listen mode the host is the editor itself, so it has no process, output tab or console input; broadcast
  reaches the client processes only.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.pie_console_broadcast {"line": "<line>"}
editor.pie_instance_log
editor.pie_instance_set {"instance": "<instance>"}
editor.pie_instances
```
