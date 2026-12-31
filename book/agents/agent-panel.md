# Hosted Agent panel

Open **Window → Agent**, or run `editor.command {"run":"window.open_agent"}`
from an agent or the keyboard command palette. Nothing starts until you configure
an executable in Preferences → Agents → Agent commands and press Start.
The panel never contacts any service by itself. A chosen executable may contact
services using its own configuration; no provider or credentials are installed.

## Configure a command

The `agents.commands` preference is a JSON list of names and argument vectors:

```json
[{"name":"Local assistant","command":["/path/to/my-agent","--regia-stdio"]}]
```

Edit this setting in Preferences. Like the code-editor executable setting, it is
owner-only: `editor.prefs_set` refuses it with `pref_owner_only`. There is no shell expansion. An executable
path containing spaces is one argument. Configure credentials in the external
agent's environment or its own credential manager, never in this preference.
Credential-bearing argument names and recognizable credential text are refused.

The child runs in the open project directory, with the editor user's normal OS
privileges. Modes restrict its **agent connection**, not arbitrary file or network
access by the executable. Only run commands you trust with your project.

This is a design limit (KI-ED-113, ADR-10216), not a missing check: the editor does
not ship an operating-system sandbox, because which one fits depends on the platform
and on what the agent needs (its own credentials, network, tools). A command is an
argument vector, so to confine a child you configure a sandbox launcher of your
platform as the executable and the agent as its argument; the launcher must let the
child reach the editor's loopback connection (`REGIA_TOOL_ENDPOINT`) and keep the
`REGIA_*` environment. The editor cannot verify such a wrapper, so Ask, Propose and
Act remain the guarantee about what the agent can do **through this Regia session**, nothing more.

## Confining the agent process

Hosted sessions are not sandboxed by design (X-05, ADR-11306). This section says
what the editor does enforce, what it does not, and what a sandbox launcher you
configure must keep so the session still works.

**What Regia enforces.** Calls on the session's connection use a per-session
token on a private loopback listener. The session's mode is intersected with the
project's permissions, a pending plan closes the mutation gate, Propose stages live
edits for your approval, and every call keeps the normal audit and change
provenance. Stop revokes the token before it ends the process group (Unix) or job
object (Windows).

**What it does not.** The child is an ordinary program running as you, in the
project directory. Outside the agent protocol it can read and write any file your
account can, use the network, and start other programs. It also **inherits the
editor's whole environment**: a credential variable set for the editor (an API key,
a cloud token) is visible to the agent. For displayed and stored messages, the session redacts its token and the values
of environment variables whose names contain `token`, `secret`, `password` or
`api_key` (case-insensitive). This name-based filter does not cover credentials
under other names or values the child transforms before printing.

**What a launcher must keep.** Configure the launcher as the executable and the
agent as its arguments. The launcher must:

- pass standard input and standard output through to the agent (standard error is
  discarded);
- leave the agent able to connect to the loopback address in `REGIA_TOOL_ENDPOINT`,
  so do not give it a separate network namespace;
- pass these four variables through unchanged: `REGIA_AGENT_LINE_PROTOCOL`,
  `REGIA_TOOL_ENDPOINT`, `REGIA_TOOL_TOKEN` and `REGIA_TOOL_ID` (on Windows also
  `SystemRoot`, which the socket stack needs);
- stay in the process group (Unix) or job (Windows) the editor starts it in, or end
  the agent when it ends itself. A launcher that detaches into its own session
  survives Stop; the token is still revoked, so it can no longer reach Regia.

Those four variables are all the agent needs from the editor. The test
`x05_a_launcher_that_clears_the_environment_keeps_the_connection_and_the_modes`
configures a launcher that clears every other variable: the agent connects, Ask
still refuses an edit with `F0012`, Act runs it, and Stop revokes the token.
The fixture checks every environment-variable name and rejects a canary inserted
before clearing. Its macOS process also has the CoreFoundation startup variable
`__CF_USER_TEXT_ENCODING`; that name is checked explicitly, as is `SystemRoot`
on Windows. The launcher does not forward the CoreFoundation variable.

**Example for Linux (bubblewrap).** Regia's tests do not run this example; adapt it
to your system. Save it as a script outside the project, for example
`~/bin/regia-agent-confined`, make it executable, and configure
`{"name":"Confined assistant","command":["/home/me/bin/regia-agent-confined","/opt/my-agent/agent","--regia-stdio"]}`:

```sh
#!/bin/sh
# Only the session variables and a minimal PATH reach the agent. The home folder and
# /run/user (keyring, gpg-agent, ssh-agent, D-Bus session bus) are replaced by empty
# tmpfs mounts, the project (the current directory) stays writable, and the rest of
# the file system is read-only. --dir "$PWD" creates the mountpoint and any missing
# parent directories before --bind "$PWD" "$PWD" (required when the project lives
# under $HOME, because --tmpfs "$HOME" removes its path inside the sandbox).
# Limit: --ro-bind / / keeps the same uid (no user namespace) and does not hide
# other readable paths or sockets outside $HOME and /run/user (for example under
# /var or /run). The network namespace stays shared so the editor's loopback
# endpoint remains reachable, which also leaves abstract Unix sockets (such as an
# abstract D-Bus session bus or X11 socket) reachable. For stricter confinement,
# replace --ro-bind / / with a minimal root or run the editor under a separate
# standard user account or in a VM.
exec env -i \
  REGIA_AGENT_LINE_PROTOCOL="$REGIA_AGENT_LINE_PROTOCOL" \
  REGIA_TOOL_ENDPOINT="$REGIA_TOOL_ENDPOINT" \
  REGIA_TOOL_TOKEN="$REGIA_TOOL_TOKEN" \
  REGIA_TOOL_ID="$REGIA_TOOL_ID" \
  PATH=/usr/bin:/bin \
  bwrap --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp \
    --tmpfs /run/user --tmpfs "$HOME" \
    --dir "$PWD" --bind "$PWD" "$PWD" --chdir "$PWD" \
    --unshare-pid --die-with-parent -- "$@"
```

A project under `$HOME` needs `--dir "$PWD"` after `--tmpfs "$HOME"` (or binding
the project at a mountpoint outside `$HOME`, such as `/work`, when starting from
a minimal root), because the empty home tmpfs removes the destination path before
`--bind` runs. An agent installed under your home folder is hidden by
`--tmpfs "$HOME"` in the same way: add
`--dir <its folder> --ro-bind <its folder> <its folder>` after that option so
bubblewrap creates the destination directory (and any missing parents) before
binding it. If your system does not have `/run/user`, omit `--tmpfs /run/user`
or start from a minimal root instead of `--ro-bind / /`. An agent that needs its
own credentials needs them added back explicitly, which is the point: you choose
what it sees.

**macOS and Windows.** Regia does not provide a tested sandbox launcher for these
platforms. To keep an untrusted agent away from your files there, run the whole
editor under a separate standard user account or in a virtual machine.

## Session operations

`editor.agent_sessions` takes the following parameters. The method requires the
project's `tools` permission, including for `list`; the human panel calls the same
operation in-process. No hosted child or scoped tool may change sessions or approve
its own work through this method.

| Parameter | Meaning |
|---|---|
| `action` | `list` (default), `start`, `stop`, `send`, `mode`, `staged`, `acknowledge`, `undo_turn`, or `retry_turn` |
| `command` | Configured display name, required for `start` |
| `session` | Numeric session id, required for `stop`, `send`, `mode`, `staged`, `acknowledge`, `undo_turn`, and `retry_turn` |
| `mode` | `ask` (default for start), `propose`, or `act` |
| `text` | `send` message (or override prompt for `retry_turn`), 1–8192 bytes |
| `approve_plan` | `send` a boolean plan decision instead of `text` |
| `approve` | `staged`: `true` runs the chosen staged calls, `false` discards them |
| `items` | `staged`: staged call ids to decide, at most 32 (default: all of them) |
| `turn` | `undo_turn` / `retry_turn`: turn id to undo or retry (default: the session's latest turn) |
| `force` | `undo_turn` / `retry_turn`: `true` also undoes later edits made by you or another session |

```json
{"action":"start","command":"Local assistant","mode":"ask"}
{"action":"send","session":1,"text":"Describe the selected entity."}
{"action":"mode","session":1,"mode":"act"}
{"action":"send","session":1,"approve_plan":true}
{"action":"staged","session":1,"approve":true,"items":[2]}
{"action":"staged","session":1,"approve":false}
{"action":"acknowledge","session":1}
{"action":"stop","session":1}
```

`list` returns `{commands,sessions}`. Other actions return the affected session:
`{id,name,mode,running,restored,attention,messages,plan,history,history_error,staged,current_turn,turns,accepted_kinds}`. A message has
`{mode,role,text,turn?}`; every entry keeps its reception-time mode and, for user turn starts, the optional `turn` id. A plan has
`{steps,approved,revision}`. A staged call has `{id,method,params,preview,restored}`; see
[Propose and staged calls](#propose-and-staged-calls). No response includes tokens, environment variables or command
arguments. History lives in `.regia/agent_sessions/<pid>-<timestamp>-<id>.jsonl`;
each row has `format_version: 1`, `agent`, `session`, and `message`. The latest
256 messages are kept per session, written using a temporary file and rename.
Existing files remain available after restart; old sessions are not restarted,
but a session that left staged calls comes back stopped so they can be decided
(see [Staged calls after a stop or restart](#staged-calls-after-a-stop-or-restart)).
`history` is a display path: invalid Unicode uses replacement characters, while
file operations retain the native OS path.
`history_error` also covers a staged-queue save failure. Pending calls stay in memory, but may not
survive a restart while this warning is set. After resolving the filesystem problem, repeat
`action: "stop"` for that session to retry both saves; a successful retry clears the warning.

## Modes and plans

- **Ask only** permits the Read permission class. `editor.select` is refused with
  `F0012` and leaves the selection untouched.
- **Act** uses the project's normal permissions. It cannot control agent sessions.
  The Review permission is absent by default; granting it explicitly retains its
  normal effect in Act. Each call retains the standard parameter validation,
  rate limits, audit and change provenance.
- **Propose** allows text-file proposals through `review.propose`, accepted in
  **Agent Changes**, and `review.reject`. Live `editor.*` edits are staged for
  approval instead of running (below). Read calls run immediately.

An arriving plan closes the mutation gate until the user approves it. Read calls
remain available. Changing modes does not approve a plan; rejecting it leaves the
gate closed. A new plan replaces the pending or approved one. The checklist is
keyboard-operable; review each step and press Approve plan, or Reject plan.

## Propose and staged calls

In Propose mode, a call to a synchronous `editor.*` method of the EditScene or Assets
permission class does not run. After the usual permission and plan checks it is
**staged**: the editor keeps the method, its parameters and a preview, and answers
the agent at once:

```json
{"staged":true,"staged_id":3,"pending":1,
 "preview":{"summary":"Create an entity (name, transform, optional parent) as one undoable entry, like the outliner's create",
            "permission":"edit_scene","touches":["new entity \"Crate\""]}}
```

`preview.touches` lists what the call would touch, read from its parameters
without running it: entities named by id (`entity 42 "Lamp"`, or `(missing)`),
project files named by path, a new entity for create-style methods, or
`the current selection` when an entity method names none. It is a guide, not a
dry run: the method's own handler runs only when the call runs. What the editor can
check without running it is checked when the call is staged (KI-ED-112, ADR-10216):
the parameters must be an object, every parameter the method's schema marks
required must be present, and every parameter present must have its schema type.
A call that fails these is refused at once with `session_staged_invalid` (nothing
is staged), so the agent learns of it from its own call, not from the owner's
approval.

### Naming an entity an earlier staged call creates

A staged `editor.spawn` has no entity yet, so a later call cannot name its id.
Pass `{"staged_ref": <staged_id>}` where the id goes (an entity parameter such as
`parent`, or an item of an `entities` list), with the `staged_id` the creating call
answered:

```json
{"method":"editor.spawn","params":{"name":"Door"}}
{"method":"editor.spawn","params":{"name":"Handle","parent":{"staged_ref":1}}}
```

The reference must name an earlier, still staged call of the same session that
creates an entity (`spawn`, `duplicate`, `paste` or `create_entity` methods, which
answer `entity`); anything else is `session_staged_invalid` when staged. At
approval the reference becomes the entity id the creating call made, inside the
same undo transaction. If the creating call was not among the approved ones, the
approval fails with `session_staged_failed` and nothing is applied. The preview
reads `the entity staged call 1 creates`.

The panel lists the staged calls under **Staged editor calls**. Check calls with
**Include staged call**, then press **Approve checked calls** or **Reject checked
calls**, or decide every call with **Approve all staged calls** or **Reject all
staged calls**. The protocol equivalent is `action: "staged"` with `approve` and
optional `items`.

- **Approve** runs the chosen calls in the order they were staged, through the
  same dispatcher, permission checks, audit and provenance as a live call, inside
  one undo transaction labeled `Agent proposal (N calls)`: one Undo removes all of
  them. If one call fails, the calls before it are reverted, none stay applied,
  and the decision fails with `session_staged_failed` naming the call. Calls not
  chosen stay staged.
- **Reject** discards the chosen calls; nothing runs and the world is unchanged.

### Previewing staged calls

**Preview checked calls** runs the checked staged calls inside the same undo
transaction approval uses, then aborts that transaction. The world, the undo
stack and the audit log stay as they were, and the staged calls stay queued.
The reply is not a session snapshot. It carries:

- `ok` — false when a staged call fails. `failed_at` is that call's id and
  `error` is the call's message. The calls before it are reverted with the abort.
- `diff` — `added` and `removed` are `{guid, name}` rows. `changed` rows are
  `{guid, name, components}` where each component is `{type, fields}` and each
  field is `{path, before, after}`. A name or parent change is a component
  whose `type` is `name` or `parent`. The diff stops at 500 entities and 50
  fields on one entity; `truncated` is then true.
- `screenshots` — `before` and `after` are project-relative PNG paths, or null
  when that side was not captured. Pass `screenshots: true` to require a shot.
  With no viewport open the diff is still returned and `error` is
  `session_preview_no_viewport`. Omit `screenshots` (or pass false) and a shot
  is taken only when a viewport is already open.
- `elapsed_ms` — how long the preview took.

`session_preview_too_large` is the `error` string when the diff is truncated
and a viewport was not required. `session_staged_busy`, a bad `items` list and
a queue staged in another project are still hard errors and return no diff.
The panel shows the before and after images side by side and the diff tree.
Approve and Reject stay available. The protocol call is `action: "staged_preview"`
with the session id, optional `items`, and optional `screenshots`.

Read-only calls are never staged, so they see the world without the staged edits.
The queue holds at most 32 calls and 8 MiB of saved data (more is refused with `session_staged_full`).
The byte check includes the whole serialized queue and the candidate call before it is accepted,
so every accepted queue fits the restore limit. A refused call leaves the queue, ids and staging transcript unchanged.
Switching away from Propose keeps the queue for the owner to decide, and so does
stopping the session (below). Calls that manage history or replace the world (`editor.undo`,
`editor.redo`, `editor.history_jump`, the `editor.transaction_*` calls, opening
levels, projects or prefabs, `editor.command` and `editor.menu_invoke`), deferred
methods, and calls outside `editor.*` (for example `scene.spawn`) cannot be staged
and still return `seat_staging_unsupported`. Approval needs no open undo
transaction; with one open it returns `session_staged_busy`.

### Staged calls after a stop or restart

Staged calls wait for the owner, not for the agent (KI-ED-112, ADR-13115):

- **Stop.** When a session stops for any reason (Stop, the agent exiting, an output
  failure, a project change or the editor closing), its staged calls stay listed
  with the stopped session, and the transcript records `Kept N staged calls for
  review`. They can still be approved or rejected; approval runs them with the
  stopped agent's identity, permissions and provenance, as one undo entry. The
  agent is not told of the decision, since it is no longer running.
- **Saved queue.** Whenever the queue changes (a call staged or decided, or the
  session stopped), it is written next to the session's history as
  `.regia/agent_sessions/<pid>-<timestamp>-<id>.staged.json`, using a temporary
  file and rename. The file holds `format_version: 1`, the agent name, the mode and
  each pending call's id, method, parameters, preview and, for every entity id in
  its parameters, that entity's guid. It is removed once the queue is empty. The
  file is editor-local session state like the history, not a project asset.
- **Restart.** When the project opens again, each saved queue comes back as a
  stopped session with `restored: true`, a new session id, its transcript from the
  history file, and attention set. The panel shows **Restored after a restart:
  review, then approve or reject** above the calls. Each call is checked again
  before it is listed: it must still be a method Propose can stage, and its
  parameters must still fit the method's schema (including `staged_ref`s to
  earlier calls). A call that fails is dropped and named in the transcript
  (`Dropped staged call N (method): reason`); unreadable files, files over 8 MiB,
  symbolic links and other format versions are skipped.
- **Entities after a restart.** Entity ids are not stable across editor runs, so a
  restored call's entity ids are matched to the entities that now carry the guids
  saved with the call. An entity that is gone, or one that had no guid when the call
  was staged, fails the approval with `session_staged_failed` naming the entity,
  and nothing is applied.
- **Another project.** Calls restored for, or staged in, a project other than the
  open one can be rejected but not approved (`session_staged_other_project`).

## Child protocol, version 1

The child receives `REGIA_AGENT_LINE_PROTOCOL=1`, `REGIA_TOOL_ENDPOINT` (private
loopback WebSocket URL), `REGIA_TOOL_TOKEN` (in-memory bearer token), and
`REGIA_TOOL_ID`. A Rust adapter can use
`regia_agent::client::Client::connect_tool_from_env`. The master token is never
passed to the child. The token is revoked on Stop, output failure, project change,
child exit, and editor shutdown.

Stdout is UTF-8 JSON, one object per line, flushed after each object:

```json
{"kind":"message","text":"I found three lights."}
{"kind":"plan","steps":["Select the light","Adjust its intensity"]}
{"kind":"accepts","kinds":["retry"]}
{"kind":"turn_end"}
```

Other output is ignored; stderr is discarded. A recognized `message`, `plan`,
`question`, `accepts`, or `turn_end` object with invalid fields stops the
session. An `accepts` line declares at most 32 capability names (1–32 printable
ASCII bytes each) for additive editor → child lines; a v1 child that never
prints `accepts` receives only the base v1 lines. A message is at most 8192 bytes;
a whole line at most 16384 bytes; a plan has 1–32 nonempty steps of at most 512
bytes each. Oversized lines or queue overflow stop the session. Tokens and values
of credential-named environment variables are redacted before display or storage;
recognizable credential-bearing lines are omitted. Do not print credentials:
arbitrary secrets cannot be inferred reliably from prose.

Stdin also carries flushed JSON lines:

```json
{"kind":"mode","mode":"ask"}
{"kind":"message","mode":"act","text":"Proceed with the selection."}
{"kind":"message","mode":"act","text":"Proceed with the selection.","retry_of":1}
{"kind":"plan_pending","mode":"act"}
{"kind":"plan_decision","mode":"act","approved":true}
{"kind":"staged_decision","mode":"propose","approved":true,"items":[2,3]}
```

The `retry_of` field is added to a retried `message` line only when the child
previously announced `"retry"` in `accepts`.

## Agent turns (`undo_turn`, `retry_turn`, `editor.agent_turn`)

A **turn** spans one hosted session's work on one owner message or approved plan:

- **Open:** delivering `send` with `text` or `approve_plan: true` opens a monotonic
  session-local turn (`1`, `2`, …). When `agents.mark_before_plan` (default `true`)
  is enabled, approving a plan also records a project history marker named after
  the plan's first step (see [History markers](history-markers.md)).
- **Tagging:** every undo entry created by the session's calls while the turn is
  open carries `{ kind: "agent", client, session, turn }` on `editor.history`.
  Entries stay individual undo steps so the owner can still step inside a turn.
- **Close:** printing `{"kind":"turn_end"}`, a `question`, or a new `plan` closes
  the turn cleanly. Stopping the session or child exit while a turn is open marks
  the turn `interrupted: true` and keeps all of its entries (nothing is undone
  silently); the Agent panel shows **Undo the interrupted turn**.
- **Undo turn (`action: "undo_turn"`):** owner-only. Undoes back to before the
  turn's first applied entry (default: the latest turn). Refuses with
  `turn_not_undoable` if later applied entries belong to the user or another
  session unless `force: true` is passed (the panel offers **Undo them as well**).
- **Retry turn (`action: "retry_turn"`):** owner-only. Undoes the turn as above
  and resends its original message (or an optional `text` override), attaching
  `retry_of` when the child announced `"retry"` in `accepts`.
- **External clients (`editor.agent_turn`):** non-hosted clients can open and close
  their own turns with `editor.agent_turn { action: "begin" | "end", label? }`
  (`edit_scene`). Calling `begin` while open fails with `turn_open`; calling `end`
  without an open turn fails with `turn_not_found`.

The first line reports the initial mode. Wait for `plan_pending` after emitting a
plan, then for `plan_decision` with `approved: true` before making mutation calls.
The editor enforces the pending-plan gate independently of child cooperation once
the plan arrives. `staged_decision` reports the maintainers' decision on staged calls:
`approved` is `true` only if the calls ran; a failed approval or a rejection is
`false`. Protocol calls still use the WebSocket connection, not stdout.
While a session's stdout holds lines the editor has not read yet, its next call
waits until they are read, so a plan printed before a call always gates that call.
Stop revokes the token before killing and reaping the process group on Unix or the
job object on Windows, using the same platform helpers as editor launches.

## Keyboard and limits

Tab and Shift+Tab traverse the command picker, Start, session picker, Stop, mode
buttons, plan checklist and decisions, staged-call checks, Preview checked calls
and the approve or reject decisions, message field and Send. Space toggles a focused check. Enter in the message
field sends once. Buttons also use standard keyboard activation. Controls inherit
appearance scaling and theme tokens; there are no icon-only buttons. The panel
guards side effects with egui's cumulative frame number.

At most 16 sessions are retained; a stopped session is evicted before the next
start at capacity. Input and output queues are bounded. Idle ticks do not write
history or request repaint. Output and protocol arrivals wake the editor.

## Usage and budget

A child may print a usage line. Every field is optional:

```json
{"kind":"usage","input_tokens":10,"output_tokens":4,"cost":{"amount":"0.042","currency":"USD"},"note":"reported by the agent"}
```

`amount` is a decimal string of at most 24 bytes. `currency` is a 3-letter code. `note` is at most 256 bytes. The editor sums the lines with decimal arithmetic and shows the session total and each day's total, labeled "Reported by &lt;agent name&gt;". A day without a saved ordinal is labeled `saved`. The editor does not bill, store a balance, or contact a provider.

`editor.agent_sessions` snapshots add `usage` (`input_tokens`, `output_tokens`, `cost` as `[{amount, currency}]`), `budget_closed`, `usage_reported`, `usage_summary`, and `usage_days`. Usage is also stored in the session history file as rows that have a `usage` object and no `message` field, so an older reader skips them. `format_version` stays 1.

`agents.session_budget` is an owner-only preference. Empty means no ceiling. Otherwise it is a JSON object of currency code to decimal amount, for example `{"USD":"1.00"}`. When a session's reported cost in one of those currencies reaches that amount, the next non-read call from the child returns `session_budget_reached`. Read calls still run. The editor itself keeps working. `{"action":"continue_budget","session":1}` reopens edits until a later reported cost passes the amount that was current at Continue. Continue and Stop are the panel's choices. This cannot stop the child's own spending outside the protocol.

A usage line whose `kind` is `usage` but whose fields are the wrong type stops the session (`session_bad_usage`), the same as any other recognized kind with invalid fields. A child that prints no usage lines is unchanged.

While a hosted session is running, Show ▸ Agent changes outlines entities that session's current turn touched. The focus marker, the outline and camera follow are described in [Agent focus and changes](agent-presence.md).

## Errors

| Code | Meaning |
|---|---|
| `session_bad_action` | Unknown action |
| `session_bad_commands` | Invalid command list or missing command name |
| `session_bad_message` | Missing, empty or oversized text |
| `session_bad_mode` | Mode is not ask, propose or act |
| `session_bad_plan` | No pending plan or invalid decision |
| `session_bad_staged` | Nothing staged, `approve` not a boolean, or `items` names an unknown call |
| `session_busy` | Child input queue is full or closed; retry after it drains |
| `session_credentials` | Credentials found in command arguments |
| `session_io` | Cannot create listener or history |
| `session_limit` | All 16 sessions are still running |
| `session_no_project` | No project is open |
| `session_not_configured` | Command name is not configured |
| `session_not_found` | Missing or unknown session id |
| `session_owner_only` | Hosted callers cannot approve work or control sessions |
| `session_plan_pending` | The current plan awaits approval |
| `seat_staging_unsupported` | Propose cannot stage this call (see above) |
| `session_spawn` | Executable, pipes, worker, or process containment failed |
| `session_staged_busy` | An undo transaction is open; approve after it ends |
| `session_staged_failed` | An approved call failed; none of the approved calls stay applied |
| `session_staged_full` | 32 calls are already staged, or the candidate would exceed the 8 MiB saved-queue limit |
| `session_staged_invalid` | A staged call's parameters are malformed or a `staged_ref` does not resolve; nothing was staged |
| `session_staged_other_project` | The staged calls belong to another project; open it to approve them, or reject them |
| `session_stopped` | The session has ended |
| `session_bad_usage` | A usage line was recognized but a field was the wrong type or out of range; the session stops |
| `session_budget_reached` | The session's reported cost reached `agents.session_budget`; non-read calls are refused until Continue |
| `session_preview_no_viewport` | `staged_preview` was asked for screenshots and no viewport is open. The diff is still returned |
| `session_preview_too_large` | The preview diff passed 500 entities or 50 fields on one entity. The truncated diff is still returned |
| `turn_bad_action` | `editor.agent_turn` action is not `begin` or `end` |
| `turn_not_found` | Requested turn id does not exist or no turn is open |
| `turn_not_undoable` | Turn has no applied undo entries, or later edits belong to someone else without `force: true` |
| `turn_open` | `editor.agent_turn` `begin` called while a turn is already open |

`F0012` is the existing permission-denied code. Revoked connections use the existing
`tool_token_revoked` response. Usual envelope, parameter and rate-limit errors apply.

## Verification

`cargo test -p regia_editor --lib agent_sessions` launches a Rust fixture process
that reads stdin and calls `editor.select` over the real connection. It checks
Ask-only refusal, Act selection, plan locking, project permission intersection,
file review, history redaction, working directory, token revocation and idle work.
`propose_mode_stages_a_spawn_without_changing_the_world`,
`approving_runs_the_staged_calls_as_one_undo_step` and
`rejecting_leaves_the_world_unchanged` compare scene snapshots around staging,
approval with one Undo, and rejection.
`staged_preview_shows_spawn_and_move_and_leaves_the_world_unchanged` checks that
a preview's added and changed rows match the staged spawn and transform, and that
the scene text, undo fingerprint and audit log are unchanged. Further tests cover
per-item decisions and a failing call reverting the group.
`agent_sessions_staged_calls_survive_a_session_stop`,
`agent_sessions_staged_queue_restores_after_a_restart`,
`agent_sessions_a_restored_call_whose_entity_is_gone_applies_nothing` and
`agent_sessions_restore_skips_bad_files_and_calls` cover the kept queue, its file,
restoring it after a restart with entities matched by guid, and skipped files and
calls (KI-ED-112).
`agent_sessions_partial_decisions_survive_repeated_restarts` checks that decided calls never
reappear, and `agent_sessions_another_project_can_only_reject_kept_calls` checks project isolation.
`agent_sessions_restored_camera_target_keeps_its_coordinates` verifies that restored integer camera
coordinates stay numeric data when the call is approved (ADR-13319).
`agent_sessions_staged_save_failure_stays_visible_after_stop` obstructs the queue's temporary file,
checks that a successful transcript save cannot hide the queue failure, then retries and restores it.
`agent_sessions_oversize_saved_queue_is_refused_before_staging` checks the serialized byte limit
through the scoped dispatcher and verifies refusal without queue or id changes.
`x05_a_launcher_that_clears_the_environment_keeps_the_connection_and_the_modes`
runs the fixture behind a launcher that clears the environment down to the four
session variables and checks the agent's environment, Ask refusal, Act selection and
token revocation (X-05, ADR-11306).
`cargo test -p regia_editor --lib agent_panel` checks keyboard Enter at 1.5x scale,
approving a checked staged call from the keyboard in a two-pass frame, and
Preview checked calls from Tab and Enter.
`cargo test -p regia_editor --test agent_sessions` pins the disabled default and
registered panel/preferences surface.

## Attention and undo audit links

`agent.panel` aliases `editor.agent_sessions` with the same permissions and owner
checks. Both return `attention: bool` on each session snapshot. A finished session,
a child `{"kind":"question","text":"Which level?"}` line, or calls staged for
Propose approval raise an editor toast and a status-bar attention count. No OS
notification service is used. Questions use the message size and redaction rules; blank or whitespace-only questions are ignored.
`action: "acknowledge"` with `session` dismisses completion/question attention;
staged calls keep attention until the owner approves or rejects them.

Successful `edit_scene` calls that create an undo entry write `undo_entry` into
their audit row. `editor.history` entries carry a stable session-local `entry` id;
`editor.undo_to {"entry":17}` undoes that applied entry and all later entries.
It refuses missing, pruned or already-undone ids. Ids survive undo/redo and history
pruning, but do not survive closing the document's history. Calls inside an open
transaction share its reserved entry id, which commit retains. Aborted groups are
not retained undo targets. This also links approved Propose calls to their group.
Runtime hosts without undo history omit `undo_entry`, as do calls that create no entry.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.agent_sessions
editor.agent_sessions {"action": "undo_turn", "session": 1}
editor.agent_sessions {"action": "retry_turn", "session": 1}
editor.agent_turn {"action": "begin", "label": "Lighting pass"}
editor.agent_turn {"action": "end"}
editor.undo_to {"entry": 1}
```

Host methods outside the runtime schema:

```text
agent.panel
```

The [Agent seat](agent-seat.md) is a ceiling over hosted session modes and the project profile. Assist forces Propose for edits, while reads and play run directly. Off hides the panel. Drive permits Act; approvals and session controls remain maker actions.
