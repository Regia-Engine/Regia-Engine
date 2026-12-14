# Live co-editing: the edit channel

Live co-editing extends [Editor collaboration presence](collaboration.md) with an **edit channel**:
participants' structural edits travel to the host as requests, the host commits them in one order
through its ordinary undo stack, and every participant applies the same commits in the same order
(spec 127, ADR-10314, ADR-10744, ADR-11893). There is no merging of two commits and no last-writer-wins between
requests the host has already accepted: the host is the only committer, and a request either commits whole or is
refused whole with a code below. A same-document request that was only queued across a snapshot is rebased onto
the post-snapshot revisions and the host commits it, so the queued value replaces the host's for those fields.
A queued request built against a different document is dropped and produces no result frame; both worlds still
match the snapshot.

This page covers the edit channel's frames, its admission rule, the request pipeline and resync.
The presence controls (`editor.collab_host`, `editor.collab_join`, `editor.collab_leave`,
`editor.collab_participants`, `editor.collab_jump`) are documented on
[Editor collaboration presence](collaboration.md). Entity leases, Noise encryption and scopes
beyond `observe`/`edit`, and asset replication are deferred to later waves; until Noise framing
lands the channel is plaintext on the LAN, so use it only on a network whose members can already
see each other's screens.

## What the session reports

`editor.collab_participants {}` keeps every presence field and adds:

| Field | Meaning |
|---|---|
| `edit_channel` | The host's edit-channel address (`ip:port`) when a session has one, else `null`. |
| `epoch` | The session epoch the edit channel is bound to, else `null`. |
| `sequence` | The last commit sequence this editor applied (the host: the last it committed). |
| `syncing` | `true` while application is paused for a resync or the joiner's first snapshot. |
| `observers` | Accepted participant ids whose edit channel is not open: their scope is `observe` only (the host lists them; a participant sees `[]`). |
| `unreplicated_edits` | Local edits this editor made outside the edit channel that the session caught (see "Edits outside the channel"); `0` without a session. |

`manifest_counter`, `host_fingerprint` and `pin_state` arrive with the asset and crypto waves.

## Starting and ending a session

There is no separate join flow: a presence session (`editor.collab_host` with `action`
`"start"`/`"accept"`/`"reject"`, `address`, `name` and `participant`; `editor.collab_join` with
`address` and `name`; `editor.collab_leave`; `editor.collab_jump` with `participant`) carries the
edit channel.

- **Host.** The host's first presence tick opens the edit channel's TCP listener on the presence
  address (the same IP and port number; presence is UDP). `edit_channel` then reports it. When that
  port cannot be opened the session ends at once with `error: "collab_no_edit_channel"`: there is
  no presence-only co-editing.
- **Join.** When the host accepts the join, the participant connects to the host's edit channel
  (waiting at most 500 ms, once) and sends `hello` with the accepted join's nonce. An unreachable
  channel ends the join with `collab_no_edit_channel`. The participant starts from the host's level
  snapshot (`syncing` is `true` until it has loaded).
- **End.** Leaving (`editor.collab_leave`), a presence timeout or the host's departure closes the
  channel; a channel the host closes (a refused `hello`, `collab_host_left`, silence) ends the
  participant's presence session with that code in `error`. Committed edits stay in every world.

A session from both sides, one call per line (the values are illustrative):

```json
editor.collab_host {"action": "start", "address": "<lan-host>", "name": "Host"}
editor.collab_join {"address": "<lan-host>", "name": "Guest"}
editor.collab_host {"action": "accept", "participant": 1}
editor.collab_participants {}
editor.collab_jump {"participant": 1}
editor.collab_leave {}
```

## Your edit calls in a session

The edit methods do not change: `editor.set_property`, `editor.spawn`, `editor.delete`,
`editor.reparent`, `editor.add_component` and `editor.remove_component` keep their names and params,
so a script works unmodified with or without a session. While a session is live each call is
packaged as a request (entity ids become GUIDs):

| Where | What the call returns |
|---|---|
| Host | The edit runs through the host pipeline at once and commits: `{ request_id, seq, pending: false, undoable }`, plus `guid` and `entity` for `editor.spawn`. A refusal is an error whose `data.code` is one of the codes below and `data.data` the recovery data. |
| Participant | The request is sent; nothing changes locally until its `commit` comes back: `{ request_id, pending: true, guid, undoable }` (`guid` is the new entity's for `editor.spawn`). Read `sequence` (and the entity) to see it land. A participant without the `edit` capability is refused `collab_scope`. |

What a request cannot carry is refused whole with `collab_schema_mismatch` rather than applied
differently: `editor.set_property` with `entities` or `expr` (send one `entity` and a `value`),
`editor.spawn` with `rotation` or `scale` (spawn, then set them), `editor.reparent` of more than one
entity or with `keep_world`, and `editor.duplicate`. `dry_run: true` calls are never packaged: they
check against this editor's world and change nothing. An entity id without a saved GUID is
`collab_target_gone`.

## Edits outside the channel

An edit that does not go through those calls (an Inspector field, a gizmo drag, an Outliner drop,
an undo or redo, any other method that leaves an undo entry) is handled once it settles: one quiet
tick after the last change, so a drag or a slider scrub is handled once, at its end, and its
intermediate values never leave this editor.

- **An edit with a request form** is packaged: this editor undoes its own entry and sends it as
  GUID-addressed requests valued as the world holds them at the end:
  - a property edit (Inspector fields, gizmo moves, `editor.set_transform`): `editor.set_property`
    per field;
  - an added component: `editor.add_component` with its value (a component that replaced one
    already there: `editor.set_property` of the whole component); a removed one:
    `editor.remove_component`;
  - an Outliner drop or a reparent: `editor.reparent` to the new parent, plus the whole `Transform`
    when the drop kept the world pose;
  - a delete: `editor.delete` of the deleted subtrees' roots;
  - a create of one plain entity (no prefab): `editor.spawn` with its GUID, name, parent and
    translation, then its rotation and scale and each further component it was created with;
  - several of these in one undo entry: their requests in order.

  On the host they commit at once; on a participant they land with their commits (the edit shows
  its old state for the few ticks in between). A refused request leaves the level as the host has
  it.
- **Anything else** (a prefab instance, a create of several entities at once such as a paste, an
  undo or redo, an edit that a commit landed on before it settled, an entity folder that would be
  dropped on one side only) is not packaged and is counted in `unreplicated_edits`. On the host the
  whole level goes to every participant as a snapshot (their undo stacks restart, as after any
  snapshot) and the level revision moves, so a structural request already sent against the old
  level is refused `collab_stale_revision`. A same-document request still queued across that
  snapshot is rebased onto the post-snapshot revisions and then committed, so the queued value
  replaces the host's. A queued request for a different document is dropped with no result frame;
  the worlds still match. On a participant the change is put back from the host's
  snapshot: the participant is not the committer. Use the edit calls above for those edits from a
  participant.

Nothing diverges silently.

## The channel and its frames

One TCP connection per participant to the host's edit-channel port, polled without blocking by the
same pump that runs presence (at most ten steps a second; no thread). A frame is a big-endian `u32`
body length and a body; the whole frame is at most 1 MiB (1,048,576 bytes, length prefix and the
24 bytes a Noise record will add included), which fits one 512 KiB asset chunk in base64 with about
341 KiB left for the envelope. The body is one JSON object with `"v": 1` and a `kind`; every object
in it refuses unknown fields. The kinds are `hello`, `welcome`, `request`, `result`, `commit`,
`lease`, `scope`, `resync_request`, `resync_replay`, `snapshot`, `asset_manifest`, `asset_chunk`,
`asset_ack` and `keepalive`.

The frame format is a network format, not a project file: nothing is saved under the project, it is
not a frozen content format (spec 12 § 4a; spec 127 § 11), and a change to it is a change of `v`.

### Admission: the `hello` binding

The first frame on a channel must be `hello`, carrying the nonce of this editor's **accepted**
presence join. The host checks the pair (channel peer, nonce) against the presence admission table
before anything else: the nonce must name a currently accepted participant whose join came from the
same machine (the same IP address; presence is UDP and the channel TCP, so ports differ). A nonce
that is unknown, pending, rejected or expired, one accepted from another machine, or one whose
participant already has an open channel is refused: the host sends **no** `welcome`, answers with a
`result` frame whose `request_id` is `null` and `code` is `collab_unknown_participant`, and closes the
channel. A `welcome` names the participant id bound at acceptance and the session's document (the
project and level every request names); from then on every request on
that channel must name exactly that id, or it is refused `collab_participant_mismatch` before any
other check, the request-id cache included.

### Requests and commits

A request names the epoch, a random 128-bit `request_id` (32 lowercase hex digits), the bound
`participant`, the one `document` (project and level) it edits, the `base` revisions it was built
against, the `affected` entity GUIDs (at most 256, and every entity the edit touches), a `method`
and its `params`. The replicated methods are `editor.set_property`, `editor.spawn`, `editor.delete`,
`editor.reparent`, `editor.add_component` and `editor.remove_component`, with entities named by GUID
(`guid`, `guids`, `parent`).

The host runs one pass, all before any change: the binding; the request-id cache (a retry of a
committed request returns its recorded result and applies nothing; at most 4,096 ids per participant,
least recently used out); the epoch; the `edit` capability; the document; the 256 cap; the method and
params; that the targets exist; that the `base` revisions are current (structural edits also check
the level revision); the leases; then the edit, as one undo entry. A commit gets the next sequence
and is broadcast to everyone, the author included; a refusal applies nothing. Refusals are not
cached: resubmitting after a refusal re-runs the checks.

Participants apply commits strictly in sequence order through their own undo stacks. An entry
authored by someone else is labeled `"<edit> — by <name> (participant <id>)"` in the Undo History.

### Gaps and resync

A participant that sees a sequence gap pauses application (`syncing`), queues its own edits, and
asks for everything after its last applied commit. The host answers from its replay buffer (the last
4,096 commits or 32 MiB) or, when the gap is older, with a snapshot of the level split across
frames; a snapshot rebuilds the participant's world and **clears its undo stack** (remote history
beyond the buffer cannot be undone). A joiner always starts from the host's snapshot.

### Keepalive and closing

Each side sends a `keepalive` after 5 s with nothing sent; 15 s of silence closes the channel
(`collab_timeout`). A participant whose channel closes while its presence continues becomes an
observer until it joins again (new join, new acceptance, new id). The host applies at most 32
requests per channel per pump step and keeps at most 8 MiB queued per channel: a participant that
stops reading is closed `collab_slow_consumer`, never silently dropped. Host departure ends the
session everywhere (`collab_host_left`); committed work stays in every world.

## Error codes

All codes are lowercase ASCII, digits and `_`. Codes shared with presence keep the meaning
[the presence page](collaboration.md) gives them.

| Code | Meaning and recovery |
|---|---|
| `collab_unknown_participant` | (presence code) The `hello` nonce is not a currently accepted participant from this machine, or that participant already has a channel. Join again through presence and wait for acceptance. |
| `collab_participant_mismatch` | The request names a participant id other than the channel's binding. Send your own id (from `welcome`). |
| `collab_stale_epoch` | The session epoch moved on; `data.epoch` is the current one. Resync, then rebuild the request. |
| `collab_stale_revision` | The edit was built against older revisions; `data.level` and `data.entities` are the current ones. Refresh and re-apply. |
| `collab_target_gone` | A target entity no longer exists (`data.entity`). Refresh the selection. |
| `collab_too_many_targets` | More than 256 affected GUIDs. Split the edit. |
| `collab_cross_document` | The request names another project or level (`data.document` is the session's). Edit one level per request. |
| `collab_schema_mismatch` | A frame that is not a version-1 frame (unknown kind or field, wrong `v`, bad request id), an unknown method, params that do not fit, or an `affected` list that misses a touched entity. A bad frame closes the channel; a bad request is refused alone. |
| `collab_scope` | The participant lacks the `edit` capability (its channel collapsed to observer). Join again. |
| `collab_frame_too_large` | A length prefix over the 1 MiB budget, or a stream that ended inside a frame. The channel closes. |
| `collab_slow_consumer` | The participant stopped reading and 8 MiB queued. The channel closes; join again. |
| `collab_no_edit_channel` | The host could not open its edit-channel port (another program holds the TCP port of the presence address: host on another port), or the joiner could not reach it. Check that both ports are reachable on the LAN. |
| `collab_timeout` | (presence code) 15 s without a frame on the edit channel. |
| `collab_host_left` | (presence code) The host ended the session. |
| `collab_asset_bad_params` | An asset frame reached a host without asset replication enabled. |

## What this does not protect

The edit channel is admitted, not anonymous: a participant the host accepted is trusted with every
edit its scope allows, and a malicious host sees and edits everything (it is the committer). Until
the crypto wave lands, traffic is plaintext on the LAN. There is no protection against the host
machine's own compromise.
