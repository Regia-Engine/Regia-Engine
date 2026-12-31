# Editor tools (`editor.tool_*`, the Tools panel)

An **editor tool** is a separate program the editor launches from a manifest: a review queue, a
publishing calendar, an asset checker, a settings page. Each launch gets its own **scoped token**,
which can call only the methods and permissions its manifest names; the editor's own token is
never given to a tool. The tool shows up in the editor's **Tools** tab (`Panel::Tool`) with its
status, progress bars, a small panel view it describes, its log and the methods it provides.
Agents call those methods through `editor.tool_call`. A path in a call a tool makes follows the same rules as
an agent's: see [Request paths](safety.md#request-paths), `path_swapped` and `path_hard_link` included. Tools can be written in any language that
speaks WebSocket and JSON-RPC 2.0. The design record is ADR-1523.

The panel and these methods share one state: an agent sees a tool a person launched, and a person
sees progress an agent's call caused.

## Manifest: `<id>.tool.toml`

One file per tool, named after its id. The editor looks in these folders, in order, and the first
manifest of an id wins (later ones are listed as duplicates):

1. `<project>/.regia/tools/`
2. `<user dir>/tools/` (the editor's `user://` folder: `~/.local/share/RegiaEngine/regia-editor/tools/`
   on Linux, `%APPDATA%\RegiaEngine\regia-editor\tools\` on Windows)
3. `[[editor_tool]]` manifests of enabled out-of-process add-ons (a project or user file of the same
   id still wins)
4. each folder in `REGIA_TOOL_PATH` (separated like `PATH`)

```toml
format = 1
id = "red-rouge"                 # a-z, 0-9, _ and -, 1-64 bytes; the file is red-rouge.tool.toml
name = "Red-Rouge"
version = "0.4.0"
description = "Pick page, review queue and publish calendar."

[launch]
program = "uv"                   # absolute, relative to this file's folder (has a /), or on PATH
args = ["run", "red-rouge", "editor-tool"]
cwd = "."                        # relative to this file's folder (the default)
env = { RED_ROUGE_PANEL = "1" }  # never REGIA_TOOL_* or REGIA_PROJECT_DIR
autostart = true                 # launch when a project opens; ignored for project manifests

[scope]                          # what the tool's token may call
permissions = ["read", "play"]   # read, edit_scene, play, assets (never tools)
methods = ["replay.*", "camera.*", "render.out_*", "scene.query_entities"]

[[provides]]                     # methods the tool answers (editor.tool_call)
name = "pick.list"
description = "The pick page's scenes, newest first."
permission = "read"              # what a caller needs (default read)
params = [{ name = "limit", kind = "number", required = false, description = "At most this many." }]

[panel]
title = "Red-Rouge"
url = "http://127.0.0.1:8765/?panel=1"   # http/https only: the panel's "Open in browser" link
```

Unknown keys are refused, so a typo is an error, not a silently ignored setting. A manifest
that does not parse or validate is listed by `editor.tool_list` with its error; it never stops
the editor. `methods` patterns are exact names, prefixes ending in `*`, or `*`.

Format 2 may add `[requires]`. `requires.regia` is a semver range (`>=0.9.4, <0.10`). A format-1
file that sets `requires` is refused; format 1 without that key is unchanged. A tool that came
from an enabled add-on ignores `[requires]` and uses the package `[engine]` window instead.
Outside the range or the window, `editor.tool_list` still lists the tool with `launchable` false
and `reason` set to one sentence. `editor.tool_launch` then answers `tool_version_range`.
`docs/formats/editor-tool-manifest.md` is the key list.

`autostart` is honored only for manifests in the user folder or `REGIA_TOOL_PATH`: opening a
project never runs a program by itself.

## What a launch does

The editor starts a second loopback listener (once), mints a fresh token bound to the manifest's
scope, and starts the program with these environment variables:

| Variable | Value |
|---|---|
| `REGIA_TOOL_ENDPOINT` | `ws://127.0.0.1:<port>`: the tool listener (not the agent endpoint) |
| `REGIA_TOOL_TOKEN` | the scoped token; send `Authorization: Bearer <token>` |
| `REGIA_TOOL_ID` | the manifest id |
| `REGIA_TOOL_PROTOCOL` | the agent protocol version |
| `REGIA_PROJECT_DIR` | the open project's root (absent without one) |
| `REGIA_EDITOR_VERSION` | this editor's package version (`1.2.3`) |

The token is never written to disk. It is revoked when the tool exits, is stopped, or the editor
closes; the next request on a revoked token answers `tool_token_revoked` and the connection
closes. Every token may call `agent.hello`, `agent.schema`, `agent.guide`, `errors.explain` and the
tool-side methods below, plus its manifest scope; the project's `.regia/agent.toml` still applies
on top. Audit and provenance records name the caller `tool:<id>`. Each token has its own
per-second budgets, so a busy tool does not spend an agent's.

The tool's stdout and stderr (prefixed `stderr: `) fill the last 200 lines of its log. When the
process ends with a non-zero code, or is killed, the editor logs a warning and adds an
`[editor] tool stopped: exit code 1` (or `killed by signal 9`) line to that log. A tool the editor
was asked to stop ends `exited` (with its `exit_code`, null when a signal ended it); one that ended
by itself with a non-zero code or a signal **crashed** (next section). The editor itself is
unaffected, and the tool can be launched again.

## Crash containment

Each tool runs in its **own process group** (Linux and macOS: the tool leads a new group; Windows:
a job object). A stop, a kill after the stop grace, or a missed heartbeat ends the whole group, so
the processes a tool started go with it. On Windows the job also ends them when the tool exits by
itself or the editor closes; on Linux the editor ends what the tool left in its group when it sees
the exit. Processes a tool moves into a group of their own (a daemon that calls `setsid`) are
outside this.

A tool that ends **by itself** with a non-zero exit code or a signal is `crashed`, with the reason
(`exit code 3`, `killed by signal 6`): the Tools tab shows it in red with its last 20 log lines, and
`editor.tool_status` gives the reason under `failure`. Exit code 0 is a normal `exited`.

**Heartbeat** (manifest format 2, `launch.heartbeat_secs`, 5 to 3600): a tool that makes no
tool-side request (`editor.tool_poll`, `editor.tool_reply`, `editor.tool_progress`,
`editor.tool_set_view`) and has no poll waiting for that long is treated as hung, killed, and marked
`crashed` with `no heartbeat for N s`. An open long poll counts as alive, so a tool in the usual
loop above needs nothing more; a tool that works for a long time between requests sends
`editor.tool_poll { timeout_ms: 0 }` as a ping. Without the key there is no heartbeat.

**Restart** (format 2, `launch.restart`): `"never"` (the default) leaves a crashed tool crashed;
`"on-crash"` relaunches it after 1 s, then 5 s, then 30 s. A fourth crash in a row leaves it
crashed ("not restarting: it crashed after 3 restarts in a row"); a launch that ran at least 60 s
before it crashed starts the series again. Stop (or **Cancel restart** in the Tools tab) during the
wait cancels the relaunch; a manual launch starts a new series. A relaunch keeps the log, so the
crash that caused it stays visible. A stop the editor asked for is never restarted.

**Resource limits** (format 2, `launch.limits`): `memory_mb` (16 to 1048576) and `cpu_secs` (1 to
604800), applied where the OS supports them. Linux: `RLIMIT_AS` (address space, so a value far
below what the program maps stops it from starting) and `RLIMIT_CPU` per process; Windows: the job's
committed memory and user CPU time for the whole tree; macOS: `RLIMIT_CPU`, while the memory limit
is not enforced by the OS. A tool over its limit is ended by the OS and reported as a crash.
`editor.tool_health` says whether the limits are enforced.

**Log flood:** the editor takes at most 4096 log lines per tool per frame and keeps at most 4096
waiting; past that, lines are dropped (never blocking the tool's writes) and counted, and the log
says `[editor] N log lines dropped: the tool writes faster than the editor reads`.

```toml
format = 2
id = "asset-checker"

[launch]
program = "asset-checker"
restart = "on-crash"             # or "never" (the default)
heartbeat_secs = 30              # killed after 30 s without a request or an open poll
limits = { memory_mb = 2048, cpu_secs = 3600 }
```

Format 1 manifests read unchanged (no heartbeat, no restart, no limits); these keys in a format 1
manifest are refused with "it needs `format = 2`". Every format-2 key is optional.

## A tool's loop

```text
connect(REGIA_TOOL_ENDPOINT, REGIA_TOOL_TOKEN)
editor.tool_set_view { items: [...] }            # optional: what the panel shows
loop:
    events = editor.tool_poll { timeout_ms: 20000 }.events
    for event in events:
        call     -> editor.tool_reply { call, result } (or { call, error: { message, code } })
        click    -> handle the button `item`
        shutdown -> exit
    editor.tool_progress { task, fraction, state, message }   # whenever there is news
```

A request waits on its connection, so a tool that posts progress while a long poll is open uses a
second connection with the same token.

A Rust tool can connect with `regia_agent::client::Client::connect_tool_from_env()`, which reads
`REGIA_TOOL_ENDPOINT` and `REGIA_TOOL_TOKEN` and returns the client and `REGIA_TOOL_ID` (the names are
`regia_agent::scope::ENDPOINT_ENV`, `TOKEN_ENV` and `ID_ENV`).

## Agent-side methods

### `editor.tool_list`

Read-only. Param `refresh` (bool): re-read the folders first. Returns `tools` (one row per
manifest file: `id`, `name`, `version`, `description`, `source` = `project`/`user`/`addon`/`tool_path`,
`path`, `valid`, `error`, `status`, `provides` (method names), `panel` {`title`, `url`},
`autostart`, `launchable`, `reason`) and `dirs` (the folders searched, including each add-on
directory that contributed a tool, with `source` = `addon`). `launchable` is false when the
manifest is invalid or the editor is outside the tool's range. `reason` is that sentence, or
null when the tool can launch.

### `editor.tool_status`

Read-only. Params `tool` (required) and `log_lines` (default 50, at most 200). Returns `status`
(`stopped`, `running`, `stopping`, `exited`, `failed`, `crashed`), `exit_code`, `failure` (why it
failed to start or crashed), `connected` (the
tool's process is live, `running` or `stopping`, and it has made a request on its current token;
`false` once it exited), `requests`, `launches`, `calls_in_flight`,
`queued`, `tasks` (each `task`, `label`, `fraction`, `state`, `message`), `view` (the items as set),
`log` and `selected` (the panel shows it).

### `editor.tool_health`

Read-only. Param `tool` (optional; default every valid manifest). Returns `tools`, one row each:

| Key | Meaning |
|---|---|
| `tool`, `status` | the id and `editor.tool_status`'s `status` |
| `reason` | why it crashed or failed (null otherwise) |
| `launches` | launches in this editor session, relaunches included |
| `restart` | the manifest's policy: `never` or `on-crash` |
| `restarts` | relaunches in the current series (0 to 3) |
| `restart_in_ms` | time to the scheduled relaunch (null when none) |
| `heartbeat_secs` | the manifest's heartbeat (null when none) |
| `last_seen_ms` | time since the tool was last seen alive, while it runs (null otherwise) |
| `limits` | `{ memory_mb, cpu_secs, enforced }`; `enforced` is true while a launch runs under OS limits |
| `dropped_log_lines` | log lines dropped this launch because the tool wrote faster than the editor read |
| `last_crash` | `{ reason, launch, log, restarting, gave_up }` (the last 20 log lines), null until a crash |

An unknown `tool` answers `tool_unknown`. The method is named `editor.tool_health` like every
other Tools method (all of them are `editor.*`, ADR-15345).

```json
{ "method": "editor.tool_health", "params": { "tool": "asset-checker" } }
```

### `editor.tool_methods`

Read-only. Param `tool` (optional). Returns `methods`: `tool`, `name`, `qualified`,
`description`, `permission`, `params` for every provided method. Provided methods are not in
`agent.schema` (they belong to a tool, not to the editor); this list is their schema. The
`editor.tool_*` methods themselves are in `agent.schema` with full param schemas (ADR-1582). `qualified` is the method's namespaced
name, `tool.<tool>.<name>` (ADR-1554): no engine or editor method uses the `tool.` prefix, and a
provided method is only ever reached through `editor.tool_call` with its tool id, so it can never
shadow an engine method.

### `editor.tool_call`

Calls a provided method and answers with the tool's result unchanged. Params `tool`, `method`
(required), `params` (object, default `{}`), `timeout_ms` (default 25000, 1 to 600000). The
caller needs the method's declared `permission` in the project profile; a tool calling another
tool needs `editor.tool_call` in its scope and the permission in its own scope too.

```json
{ "method": "editor.tool_call", "params": { "tool": "red-rouge", "method": "pick.list", "params": { "limit": 5 } } }
```

### `editor.tool_launch`, `editor.tool_stop`, `editor.tool_click`

Mutating, permission **`tools`**, which the default profile does not grant: add `"tools"` to the
`permissions` list in `.regia/agent.toml`. A person in the panel needs no permission.

- `editor.tool_launch { tool }` → `{ tool, status, endpoint }`.
- `editor.tool_stop { tool, force }` sends `shutdown` and kills the tool after 5 s (`force`: at
  once) → `{ tool, status, force }`.
- `editor.tool_click { tool, item }` presses a button of the tool's view (the tool gets a `click`
  event) → `{ tool, item, queued }`.

### `editor.tool_panel`

Read-only. Param `tool` (optional) selects it. Focuses the Tools tab (re-adding it when it was
closed) → `{ selected, focused, tools }`. A client that wants to know whether this engine offers
editor tools looks for `editor.tool_call` or `editor.tool_panel` in `agent.hello`'s `methods`.

## Tool-side methods

Called with the tool's own token. With the agent's token (or any token that is not a launched
tool's) every one of them answers `tool_caller_required` (-32600), whatever the params: an agent
that wants to see what a tool shows reads `editor.tool_status`, and one that wants to drive a tool
uses `editor.tool_call` and `editor.tool_click`. `agent.schema` lists these methods too, with the
same param schemas as the agent-side ones, so a tool author can read them from the editor.

**Call ids** are whole numbers (JSON integers, never strings): the `call` of a poll event is the
`call` of the `editor.tool_reply` that answers it. An id that is not open answers
`tool_unknown_call`.

### `editor.tool_poll`

Param `timeout_ms` (default 0, at most 60000). Answers `{ events }` at once when work is queued,
else when work arrives or at the deadline (empty). Events (at most 64 per answer):

- `{ kind: "call", call, method, params }`: answer with `editor.tool_reply`.
- `{ kind: "click", item }`: a button of the view was pressed.
- `{ kind: "shutdown" }`: exit now (killed after 5 s).

A second poll answers the first one empty.

### `editor.tool_reply`

Params `call` (integer) and exactly one of `result` (any JSON, passed through) or `error` (a
message string, or `{ message, code }`; the caller gets `tool_error` with `data.tool_code` = your
`code`). In `agent.schema`, `result` is the empty schema (any JSON value) and `error` is a string
or an object.

### `editor.tool_progress`

Params `task` (1-64 bytes; a new id adds a task), `label`, `fraction` (0 to 1; absent or `null`
is indeterminate), `state` (`running` default, `done`, `failed`, `cancelled`), `message`. The
panel shows at most 32 tasks; above that the oldest finished task drops. Each call is also an
`events.read` record of kind `tool_progress` whose `data` is the task plus `tool`.

### `editor.tool_set_view`

Param `items` (at most 256): the panel view, replaced whole. Returns `{items}`, the number
of accepted top-level items after unknown kinds are skipped. Each item is one of:

| `kind` | Fields |
|---|---|
| `heading` | `text` |
| `label` | `text` |
| `value` | `label`, `value` |
| `progress` | `label`, `fraction` (clamped to 0-1) |
| `button` | `id` (1-64 bytes, the click's `item`), `label` (default `id`), optional `confirm` (default false) |
| `link` | `label`, `url` (`http`/`https`; opens in the browser) |
| `separator` | none |
| `image` | `path`, optional `width` (positive, at most 4096 logical points) |
| `text_input` | `id`, `label`, string `value` |
| `number_input` | `id`, `label`, finite `value`, `min`, `max`, positive `step` |
| `toggle` | `id`, `label`, boolean `value` |
| `choice` | `id`, `label`, distinct string `options`, string `value` from the options |
| `row` | string `cells`, `buttons` (`id`, optional `label` and `confirm`) |

An example of each, as `editor.tool_set_view` takes and `editor.tool_status` returns them:

```json
{ "items": [
  { "kind": "heading", "text": "Review queue" },
  { "kind": "label", "text": "3 scenes waiting" },
  { "kind": "value", "label": "Daily cap", "value": "40" },
  { "kind": "progress", "label": "Upload", "fraction": 0.25 },
  { "kind": "button", "id": "approve", "label": "Approve" },
  { "kind": "link", "label": "Pick page", "url": "http://127.0.0.1:8765/" },
  { "kind": "separator" }
] }
```

Rows, cells and row buttons share the 256-item budget. Control/button ids must be unique.
Unknown kinds are skipped with one log line per distinct kind in a replacement view.
Images must lie under the project or the tool's own manifest folder; traversal and symlink
escapes are refused. They decode on a worker and cache by path/mtime. Paths over 4096 bytes
are refused. Other text over 4096 bytes is cut. A bad known item answers `F0002` naming its index (`items[2]: ...`).
`agent.schema` gives `items` as an array (at most 256) of a `oneOf` with one alternative per
`kind`, each with its fields, limits and `required` list.

### `editor.tool_confirm`

Params `tool`, `item`, boolean `accept`; needs `tools`. Answers a pending tool-button
confirmation and returns `{tool,item,accept,answered:true}`. The callback runs in the next
frame; a replaced view or stopped/restarted tool prevents the click. This method refuses
ordinary extension dialogs (`dialog_not_found`). It cannot grant scene-edit access.

### `editor.tool_change`

Params `tool`, `item`, `value`; needs `tools`. Changes a current control with the panel's
validation. Returns `{tool,item,queued}`; unchanged values return `queued:false`.
`editor.tool_poll` delivers `{"kind":"change","item":id,"value":...}` with the control's
string, number or boolean. Invalid input answers `F0002` and preserves the value.

For `button.confirm:true`, `editor.tool_click {tool,item}` opens the editor's confirmation
and returns `{tool,item,queued:false,confirmation_required:true,dialog}`. Read `editor.dialogs`
and use `editor.tool_confirm {tool,item,accept:true}` to send the click, or `accept:false`
to cancel. The `tools` permission is required for both steps; `edit_scene` is not required.
The generic `editor.dialog_answer` retains its `edit_scene` requirement and also checks `tools`
for these confirmations. No is the default; headless tool confirmations wait for an explicit answer. Replacing the view or restarting/stopping the tool invalidates
an unanswered confirmation. [Tool view items](tool-view-items.md) gives examples and image limits.

## Error codes

| Code | JSON-RPC | Meaning |
|---|---|---|
| `tool_scope_denied` | -32005 | The method or its permission is outside the calling tool's scope. |
| `tool_token_revoked` | -32005 | The token's tool was stopped, exited or relaunched. |
| `tool_unknown` | -32001 | No manifest has this id. |
| `tool_manifest_invalid` | -32602 | The manifest of this id did not parse or validate (`editor.tool_list` shows why). |
| `tool_already_running` | -32600 | The tool is running; stop it first. |
| `tool_not_running` | -32600 | The tool is not running (or is stopping). |
| `tool_spawn_failed` | -32603 | The program could not be started, or the tool listener could not bind. |
| `tool_version_range` | -32600 | The editor version is outside `[requires] regia` or the add-on's `[engine]` window. The tool stays listed. |
| `tool_unknown_method` | -32001 | The tool does not provide this method. |
| `tool_call_timeout` | -32002 | The tool did not answer the call by `timeout_ms`. |
| `tool_exited` | -32603 | The tool exited before answering. |
| `tool_error` | -32603 | The tool answered with an error (`data.tool_code`), or it has 1024 undelivered events. |
| `tool_caller_required` | -32600 | A tool-side method was called without a tool token. |
| `tool_unknown_call` | -32001 | `editor.tool_reply` names a call that is not open. |
| `tool_grant_required` | -32005 | The tool asks for more than `read`, and this project has no covering yes. A headless or agent launch returns this and does not wait. |
| `tool_grant_denied` | -32005 | This project already refused this ask, or a wider one. A smaller ask stays refused. |
| `tool_grant_caller` | -32005 | A launched tool called `editor.tool_grant`. Nothing was written. |
| `tool_grant_no_project` | -32600 | `editor.tool_grant` or `editor.tool_grants` was called with no project open. |
| `tool_grant_io` | -32603 | The grant file could not be read or written safely, or it is newer or corrupt. It is not treated as a yes. |

Bad parameters answer `F0002`; a missing permission `F0012`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.tool_click {"tool": "<tool>", "item": "<item>"}
editor.tool_change {"tool": "<tool>", "item": "<item>", "value": "updated"}
editor.tool_confirm {"tool": "<tool>", "item": "<item>", "accept": true}
editor.tool_health {"tool": "<tool>"}
editor.tool_launch {"tool": "<tool>"}
editor.tool_list
editor.tool_methods
editor.tool_panel
editor.tool_poll {"timeout_ms": 5000}
editor.tool_reply {"call": 1}
editor.tool_status {"tool": "<tool>", "log_lines": 200}
editor.tool_stop {"tool": "<tool>"}
editor.tool_grant {"tool": "<tool>", "allow": true}
editor.tool_grants {"tool": "<tool>"}
```

## Permission grant

A tool whose manifest asks for a permission other than `read` (`edit_scene`, `play` or `assets`)
needs a yes for that ask before it launches in a project. The Tools panel shows the permissions
and the method patterns in plain words and stores the answer in
`<project>/.regia/tool-grants.toml` (`format = 1`, one `[[grant]]` row per tool id: `id`, `allow`,
`permissions`, `methods`). The answer is not written into the tool manifest. A missing file means
the ask has not been answered. A later manifest that asks for a permission or a method pattern the
stored row does not cover asks again. The same or a smaller ask after a no stays refused
(`tool_grant_denied`) and does not open the dialog again.

A tool whose permissions are empty or only `read` never asks, even when it names method patterns,
and that launch does not read the grant file.

`editor.tool_grant` takes `tool` and `allow` (`true` records a yes for the manifest's current ask,
`false` records a no). It needs `edit_scene`. A launched tool that calls it gets
`tool_grant_caller` and nothing is written. With no project open the code is
`tool_grant_no_project`. A read-only manifest returns `{ stored: false, read_only: true }` and
writes nothing. `editor.tool_grants` takes an optional `tool` and returns
`{ grants: [{ id, allow, permissions, methods }] }` (read). A symbolic link, a newer `format`, or
a file that does not parse is `tool_grant_io` and is not treated as a yes.

An agent or a headless editor never waits on the dialog. A missing covering grant refuses the
launch with `tool_grant_required`. The panel's **Allow** and **Refuse** buttons are the same
record as `allow`.

A stored yes does not widen the token. The token still gets only the permissions and method
patterns in the manifest. A row that names `tools` does not put `tools` on the token, and it does
not cover an ask for `assets` when `assets` was not in the row. A pattern `scene.query_*` does not
cover `scene.apply_edits` or `*`. A yes for one tool id does not cover another id.

## Wake and a pending provider job

Queueing an in-process `editor.tool_call` wakes the editor, the same way a request that arrived
on the master listener already does, so the idle keep-alive is not what delivers the call.
`editor.tool_reply` still answers the waiting caller.

`editor.generative_asset` `start` calls `editor.tool_call` with `timeout_ms` 600000. A result
that is exactly `{"pending": "<job>"}` stays in the provider phase (`status.job` is that id) and
is not validated. A later tick calls `editor.tool_call` again with `params` `{"job": "<job>"}`
on the same tool and method, or the tool's `editor.tool_reply` delivers the later result. There
is no fixed 120 second deadline. `job` is 1–128 bytes of letters, digits, `_`, `.`, `:` and `-`,
with no `..`. A pending object that has any other field (including `path`) is
`generative_bad_output` and is not staged. `{ path, license }` is still the result that is
validated and staged.
