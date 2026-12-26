# Agent seat

Choose **drive**, **assist**, or **off** in Project Settings ▸ Agent, or at a terminal:

```sh
regia project seat assist --project ./MyProject
regia project seat drive --project ./MyProject
regia project seat off --project ./MyProject
```

The project stores `[agent] seat` in `Regia.toml`. A missing key means `assist`.
A running game reads it from the folder that holds its token and permission profile (`AgentSettings::project_dir`
when set), else from its asset root.
The seat is a ceiling over `.regia/agent.toml`; it never grants a permission the profile denies.
This is cooperative control, not a sandbox or a security feature. An assistant with shell access
can run the maker's CLI command or edit the manifest.

| Seat | Behavior |
|---|---|
| off | Hides the Agent panel and agent suggestions. The token-protected loopback protocol remains available for maker automation such as tests. |
| assist | Offers Ask and Propose. Reads, screenshots and play tests run directly. Editor edits become proposals in Agent Changes, even when the profile permits direct edits. |
| drive | Offers Ask, Propose and Act. Act applies permitted edits to the undo stack and lists them in Agent Changes. The Driving badge's Stop button selects assist. |

Hosted assistants and outside clients use the same proposal queue. A setup-created assistant
credential identifies an outside assistant; a client-supplied name or role is a display label.
The ordinary project token and `.regia/agent/assistant-token` identify assistant connections. Outside clients use `.regia/agent/assistant-token`
through `Client::connect_assistant`; the ordinary token has the same seat ceiling. Keep credentials
out of logs and messages. An outside session follows maker seat changes until the maker selects an
explicit Ask or Propose session mode.

| Call class | Assist behavior | Drive / Act behavior |
|---|---|---|
| Read, screenshots | Direct | Profile |
| Play, including play tests | Direct | Profile |
| Editor EditScene or Assets | Staged in Agent Changes | Profile, applied with history |
| `editor.undo`, `editor.redo`, `editor.save`, `editor.save_level`, history/world replacement | Refused: `seat_staging_unsupported` | Profile |
| Mutations outside `editor.*` | Refused: `seat_staging_unsupported` | Profile |
| `review.propose`, `review.reject` | Direct proposal management | Profile |
| `editor.notifications_post` | Direct suggestion | Profile |
| `project.seat_set` | Direct lowering | Direct lowering |
| Build, Tools | Refused by the ceiling | Profile |
| Review approval and session controls | Maker controls | Maker controls |

Ask permits reads. Propose stages edits even under drive. Approving queued edits runs them together
as an undo step; rejecting leaves the scene unchanged. Undo, redo and save act on existing history
or disk, so they cannot be staged as part of that undo step.

`editor.agent_changes_state` includes `proposals` for editor calls (`session`, `id`, `method`,
`params`, `preview`) and `applied` entries (`seq`, `method`, `summary`, `client`). Accept or reject
an editor proposal in Agent Changes; the controls remain available to review a session allowed
while off.

```json
{"method":"editor.agent_changes_state","params":{}}
```

Read the seat:

```json
{"method":"project.seat","params":{}}
```

Lower it:

```json
{"method":"project.seat_set","params":{"seat":"assist"}}
```

An agent can lower drive → assist → off. Raising returns `seat_owner_only`; unknown values return
`seat_invalid`. Use Project Settings or the CLI to raise it. `seat_io` reports a manifest read or
write failure. `seat_permission_denied` reports a permission class above the ceiling.

An assistant connecting while off produces a notification with **Disconnect** and **Allow for this
session**. Allow grants assist behavior for that connection without changing the project seat.
The maker's editor commands are:

```json
{"method":"editor.seat_client","params":{"session":42,"action":"allow"}}
{"method":"editor.seat_client","params":{"session":42,"action":"disconnect"}}
```

Use the session id from `editor.agent_sessions {"action":"list"}`. These controls refuse assistants
with `session_owner_only`; an absent session is `session_not_found`, and an invalid action is
`session_bad_action`. Calls while off return `seat_off`; a disconnected connection is
`seat_disconnected`. A full connection/session list returns `session_limit`.

`regia setup connect --mode local` and `--mode copilot` select assist; `--mode orchestrate` selects
drive. Connecting while off returns `seat_off` without changing it. `--remove` leaves the seat;
`--remove --seat off` also turns it off. Setup writes a separate assistant credential, used by
`regia mcp`. Existing clients must run setup connect again to obtain it.

Suggestions appear as Agent Changes proposals or notifications. An optional Show me action uses
a panel id or the target shape from `agent.open_in_editor`. Opening happens when the maker selects the action:

```json
{"method":"editor.notifications_post","params":{"text":"Inspect the selection","show_me":{"panel":"inspector"}}}
{"method":"editor.notifications_post","params":{"text":"Review the light placement","show_me":{"entity":4294967297}}}
{"method":"editor.notifications_post","params":{"text":"Review the script","show_me":{"file":"src/game.rs","line":12}}}
```

Agent Changes ▸ Save level and the save alias use the existing level save handler:

```json
{"method":"editor.save","params":{"path":"levels/main.level.ron"}}
```

`regia upgrade-project --project ./MyProject --write` adds missing `[agent] seat = "assist"` and
`[project] gameplay = "rust"`. Existing choices survive, and repeating the upgrade changes neither key.
The upgrade and `regia project seat` change only these lines; comments and key order stay.

Maker automation uses a separate, in-memory run grant issued by the local launcher. The session harness
passes a random credential and an explicit method scope to its child through `REGIA_AUTOMATION_TOKEN`
and `REGIA_AUTOMATION_METHODS`; it does not publish that credential in the project token file. A host can
issue a narrower grant through `AutomationTokens::issue` and revoke its run id. Each call checks the grant,
project root, method scope and profile again at dispatch. No protocol method mints a grant. Requests cannot
claim automation through a label or flag. Grants cannot approve another client's work or change its session.
A lowered seat revokes run grants, cancels queued proposals and removes Allow-for-this-session allowances.
`seat_grant_scope` means the run does not cover an operation; `seat_grant_revoked` means its grant ended.
The ordinary token still authenticates on the local socket, but it remains subject to the assistant ceiling.
CLI commands that edit a running application with that token, such as `regia render` and `regia bake captures`,
need `seat = "drive"`.
Automation grants connect through the loopback WebSocket endpoint.
The editor gives each game it starts such a grant and uses it for the maker's own panels: the remote
Inspector, the Game tab's free camera, asset pushes and the profiler. An assistant that asks the editor to
edit a running game (`editor.remote_set`, `editor.game_free_camera`) needs the `drive` seat, as it does
when it calls the game itself; under `assist` the answer is `seat_staging_unsupported`.

Lowering the seat cancels queued requests with `seat_lowered`, clears pending proposals, and revokes run grants. Opening another project reloads its permission profile and invalidates the previous project’s pending work.

Lowering a seat on a running LAN device listener closes its existing network connections and
rebinds the listener to loopback. Read the advertised endpoint again before reconnecting.
If rebinding fails, the old LAN listener stays closed; restart the application before reconnecting.
Disconnect also closes an idle local socket or named pipe without waiting for another request.
Outside sessions keep their original project root: after switching projects, reconnect to start
a fresh session under the destination project's seat and permission profile. Pending proposals
from the previous project are canceled.

The audit log records a queued proposal with outcome `staged` and no undo entry. Approval records each applied call as `ok`, linked to its undo transaction.
