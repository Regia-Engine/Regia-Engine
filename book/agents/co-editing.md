# Live co-editing: the edit channel

Live co-editing extends [Editor collaboration presence](collaboration.md) with an encrypted **edit
channel**: participants' structural edits travel to the host as requests, the host commits them in
one order through its ordinary undo stack, and every participant applies the same commits in the
same order (spec 127, ADR-10314, ADR-10744, ADR-11893, ADR-15621). There is no merging of two
commits and no last-writer-wins between requests the host has already accepted: the host is the
only committer, and a request either commits whole or is refused whole with a code below. A
same-document request that was only queued across a snapshot is rebased onto the post-snapshot
revisions and the host commits it, so the queued value replaces the host's for those fields. A
queued request built against a different document is dropped and produces no result frame; both
worlds still match the snapshot.

This page covers the edit channel's Noise `NX` transport and host pinning, scopes, entity leases,
the request pipeline, asset replication, session-log export, offline session archives, UI panels,
resync and error codes. The presence controls (`editor.collab_host`, `editor.collab_join`,
`editor.collab_leave`, `editor.collab_participants`, `editor.collab_jump`) are documented on
[Editor collaboration presence](collaboration.md).

## What the session reports

`editor.collab_participants {}` (and `editor.collab_host`, `editor.collab_join`,
`editor.collab_leave`) keeps every presence field and adds:

| Field | Meaning |
|---|---|
| `edit_channel` | The host's edit-channel address (`ip:port`) when a session has one, else `null`. |
| `epoch` | The session epoch the edit channel is bound to, else `null`. |
| `sequence` | The last commit sequence this editor applied (the host: the last it committed). |
| `manifest_counter` | Current asset manifest counter (`0` before the first asset commit, `null` when off). |
| `counters` | Edit-channel traffic and outcome counters (`bytes_in`, `bytes_out`, `commits`, `requests`, `resyncs`, `snapshots`, and host `replays`/`pushed_snapshots`/`refusals`), or `null` when off. |
| `syncing` | `true` while application is paused for a resync or the joiner's first snapshot. |
| `observers` | Accepted participant ids whose edit channel is not open: their scope is `observe` only (the host lists them; a participant sees `[]`). |
| `host_fingerprint` | The host's Noise `NX` static public key fingerprint (first 16 hex digits), or `null` when unavailable. |
| `pin_state` | On a participant: `"pinned"` once verified against `.regia/collab/known_hosts.ron`, else `"unpinned"`; `null` on the host or when off. |
| `unreplicated_edits` | Local edits this editor made outside the edit channel that the session caught (see "Edits outside the channel"); `0` without a session. |

## Starting and ending a session

There is no separate join flow: a presence session (`editor.collab_host` with `action`
`"start"`/`"accept"`/`"reject"`, `address`, `name` and `participant`; `editor.collab_join` with
`address` and `name`; `editor.collab_leave`; `editor.collab_jump` with `participant`) carries the
edit channel.

- **Host.** Hosting at port `0` reserves both the UDP presence socket and the TCP edit listener
  before publishing the address and opens the edit channel immediately. Hosting at a fixed port
  opens the TCP listener on the first presence tick; when that port cannot be opened the session
  ends at once with `error: "collab_no_edit_channel"`: there is no presence-only co-editing. The
  host loads or creates its static Noise `NX` key at `<project>/.regia/collab/server.key` (using
  the `server-key` schema) when a project is open, or generates an ephemeral key without a project.
- **Scopes at admission.** Every admitted participant starts with `["observe"]` unless the host
  staged a wider scope with `editor.collab_edit_scope` before calling `accept`.
- **Join and host pinning.** When the host accepts the join, the participant connects to the
  host's edit channel (waiting at most 500 ms, once), completes the Noise `NX` handshake, and
  checks the host's static key against `<project>/.regia/collab/known_hosts.ron` (using the
  `known-hosts` schema). On first use the key is pinned; a different key at the same address is
  refused with `collab_host_key_changed`. After the handshake succeeds, the participant sends
  `hello` with the accepted join's nonce and starts from the host's level snapshot (`syncing` is
  `true` until it has loaded). An unreachable channel ends the join with `collab_no_edit_channel`.
- **End.** Leaving (`editor.collab_leave`), a presence timeout or the host's departure closes the
  channel; if session-log export is enabled on the host, leaving writes the final export first. A
  channel the host closes (a refused `hello`, `collab_host_left`, silence) ends the participant's
  presence session with that code in `error`. Committed edits stay in every world.

## Session control methods

All eight co-editing control methods share the presence method registry and return `applied: false`:

- `editor.collab_edit_scope {}` reads every participant's capabilities. With `participant` alone it
  reads one row. The host sets a scope with
  `editor.collab_edit_scope { "participant": 2, "capabilities": ["observe", "edit"] }`.
  `participant` may be a pending or accepted participant id. Acceptance grants the staged set. A
  change after acceptance takes effect immediately and broadcasts a `scope` frame. Capabilities are
  `observe`, `edit`, `assets_read` and `assets_write`, and `observe` is always granted. Removing
  `edit` orphans that participant's leases under disconnect grace and refuses its edits with
  `collab_scope`. An asset push, claim or release without `assets_write`, or a pull without
  `assets_read`, is refused `collab_scope` with `data.required` naming the missing capability.
  Result: `{ applied: false, epoch, scopes: [{ participant, capabilities }] }`.
- `editor.collab_lock { "action": "acquire", "entities": ["<guid>"] }` acquires leases for this
  editor before editing. `release` drops the named leases; `release_all` drops every lease this
  editor holds. At most 256 entities per call and 10,000 combined entity leases and asset claims
  per participant. On the host: `{ applied: false, action, changed, leases }`; on a participant:
  `{ applied: false, action, pending: true, request_id, leases }`.
- `editor.collab_locks {}` reads the live lease table without network I/O.
  Result: `{ applied: false, step, digest, leases: [{ entity | path, holder, remaining_steps, gesture }] }`.
- `editor.collab_log { "from": 1, "count": 64 }` pages the in-memory session commit log (up to
  16,384 rows retained). `from` defaults to `1`; `count` is `1` to `256` (default `64`).
  Result: `{ applied: false, epoch, seq, first, rows: [{ seq, author, method, affected, outcome, undo_of }] }`.
- `editor.collab_resync {}` asks the host to resync a participant from its last applied commit (a
  no-op on the host). Result: `{ applied: false, requested, syncing, sequence }`.
- `editor.collab_export_log { "enabled": true }` (host only) toggles opt-in session-log export to
  `<project>/.regia/collab/sessions/<epoch>.jsonl` (`collab-session-log` v1, metadata and asset
  hashes only — never property values or asset bytes). Turning it on writes the log immediately and
  writes again when the session ends. `{ "enabled": false }` turns it off and writes nothing; `{}`
  writes immediately if export is already enabled. Off by default.
  Result: `{ applied: false, enabled, path, rows }`.
- `editor.collab_assets` manages project-relative source assets under `assets/` or `config/`:
  - `{ "action": "status" }`: manifest counter, row count, digest, path claims and active transfers.
  - `{ "action": "manifest" }`: refreshes the host's manifest, broadcasts `asset_manifest`, and
    returns `{ applied: false, action, manifest_counter, digest, rows }` (guests read their mirrored
    manifest).
  - `{ "action": "claim", "path": "assets/..." }` / `{ "action": "release", "path": "assets/..." }`:
    acquires or releases a path claim in the shared lease table (host; guests check `assets_write`
    and path rules, then refuse `collab_not_host`).
  - `{ "action": "pull", "path": "assets/...", "offset": 0, "is_meta": false }`: reads one base64
    chunk of at most 512 KiB with BLAKE3 hash and total size (host; guests check `assets_read`,
    then refuse `collab_not_host`).
  - `{ "action": "push", "path": "assets/...", "bytes_b64": "...", "offset": 0, "total_size": 4, "blake3": "...", "base_counter": 0, "done": true, "is_meta": false }`:
    stages chunked writes outside the asset root (up to 2 GiB per file, 64 MiB in-flight staging
    budget per participant), verifies size and BLAKE3 digest when `done` is true, publishes
    atomically by rename, logs the asset commit without consuming a document sequence number, and
    broadcasts `asset_ack` + `asset_manifest`.
- `editor.collab_archive` reads exported session logs offline (with or without a live session, on
  host or guest). It never replays edits, opens a session or touches the undo stack:
  - `{ "action": "list" }` lists canonical `<epoch>.jsonl` regular files under
    `.regia/collab/sessions/` (skipping symlinks and zero-padded stems), newest epoch first, up to
    256. Result: `{ applied: false, archives: [{ epoch, path, bytes }], truncated }`.
  - `{ "action": "open", "epoch": 1765000000 }` validates and opens one archive by epoch (never a
    path; refuses symlinks, files over 64 MiB, or more than 16,384 rows).
    Result: `{ applied: false, epoch, header, rows, canonical }`.
  - `{ "action": "rows", "from": 1, "count": 64, "author": 2 }` pages the open archive (`count` 1
    to 256, default 64; optional `author` filter).
    Result: `{ applied: false, epoch, seq, first, rows }`.
  - `{ "action": "close" }` closes the open archive. Result: `{ applied: false, closed }`.

## Your edit calls in a session

The edit methods keep their names and parameters so scripts work unchanged with or without a
session: `editor.set_property`, `editor.spawn`, `editor.delete`, `editor.reparent`,
`editor.add_component`, `editor.remove_component` and `editor.duplicate`. While a session is live
each call is packaged as a request (entity ids become GUIDs):

| Where | What the call returns |
|---|---|
| Host | The edit runs through the host pipeline at once and commits: `{ request_id, seq, pending: false, undoable }`, plus `guid` and `entity` for `editor.spawn` and `copies` for `editor.duplicate`. A refusal is an error whose `data.code` is one of the codes below and `data.data` the recovery data. |
| Participant | The request is sent; nothing changes locally until its `commit` comes back: `{ request_id, pending: true, guid, undoable }` (`guid` is the new entity's for `editor.spawn`). Read `sequence` (and the entity) to see it land. A participant without the `edit` capability is refused `collab_scope`. |

What a request cannot carry is refused whole with `collab_schema_mismatch` rather than applied
differently: `editor.set_property` with `entities` or `expr` (send one `entity` and a `value`),
`editor.spawn` with `rotation` or `scale` (spawn, then set them), and `editor.reparent` of more
than one entity or with `keep_world`. `dry_run: true` calls are never packaged: they check against
this editor's world and change nothing. An entity id without a saved GUID is `collab_target_gone`.

## Leases, undo and supersession

- **Leases.** Every committed edit acquires entity leases for its author in sorted GUID order (all
  or nothing); spawned and duplicated entities start leased by their author. Ordinary leases live
  for 30 s (300 pump steps) and refresh on any traffic from a holder with `edit` scope. Gesture
  leases expire after 10 s (100 steps) of idle time unless upgraded to a plain lease by
  `editor.collab_lock { "action": "acquire" }`. When a participant disconnects or loses `edit`
  scope, its leases expire after 15 s (150 steps) of grace.
- **Compensating undo.** Undo and redo inside a live session submit compensating commits rather
  than popping only the local stack. Each author can undo only its own commits (`collab_not_held`
  for another author's commit). When another participant commits a change to the same entities,
  earlier entries are marked no longer undoable and an undo attempt is refused
  `collab_undo_conflict` carrying the current `entities` and `level` revisions.

## Edits outside the channel

An edit that does not go through those calls (an Inspector field, a gizmo drag, an Outliner drop,
any other method that leaves an undo entry) is handled once it settles: one quiet tick after the
last change, so a drag or a slider scrub is handled once, at its end, and its intermediate values
never leave this editor.

- **An edit with a request form** is packaged: this editor undoes its own entry and sends it as
  GUID-addressed requests valued as the world holds them at the end (`editor.set_property`,
  `editor.add_component`, `editor.remove_component`, `editor.reparent`, `editor.delete`,
  `editor.spawn`). On the host they commit at once; on a participant they land with their commits.
  A refused request leaves the level as the host has it.
- **Anything else** (a prefab instance, a create of several entities at once such as a paste, an edit
  that a commit landed on before it settled, an entity folder that would be dropped on one side
  only) is not packaged and is counted in `unreplicated_edits`. On the host the whole level goes to
  every participant as a snapshot (their undo stacks restart, as after any snapshot) and the level
  revision moves. A same-document request still queued across that snapshot is rebased onto the
  post-snapshot revisions and then committed; a queued request for a different document is dropped.
  On a participant the change is put back from the host's snapshot.

Nothing diverges silently.

## Editor UI integration

- **Collaboration panel** (`window.collaboration`): shows host key fingerprint and pin state, each
  participant's capabilities (Observe as text; host gets Edit, Read assets and Write assets
  checkboxes per pending/accepted peer, keyboard-operable with Tab/Space/Enter), active leases, the
  session log with author filter, and the Session log export toggle.
- **Outliner, Inspector and Viewport:** entities leased by another participant show a lock badge
  naming the holder in the Outliner, a read-only notice disabling fields in the Inspector, and a
  soft holder-colored silhouette tint in the viewport.
- **Undo History panel:** marks remote entries with their author's color dot and name, flags
  entries superseded by intervening commits as no longer undoable, shows when a snapshot resync
  cleared the stack, and blocks local undo of another participant's top entry with a status hint.
- **Activity panel:** includes a Session archives section with Refresh archives, Open archive
  buttons per listed epoch, header summary, paged rows, and Close archive (all keyboard-operable).

## The channel and its frames

One TCP connection per participant to the host's edit-channel port, polled without blocking by the
same pump that runs presence (at most ten steps a second; no thread). Every post-handshake frame
travels inside an ordered Noise `NX` ChaCha20-Poly1305 record (`regia_net::crypto::SecureLink`
`seal_record`/`open_record` with strict monotonic counters). A frame is a big-endian `u32` body
length and a body; the whole frame is at most 1 MiB (1,048,576 bytes, length prefix and 24-byte
Noise record overhead included). The body is one JSON object with `"v": 1` and a `kind`; every
object refuses unknown fields. The kinds are `hello`, `welcome`, `request`, `result`, `commit`,
`lease`, `scope`, `resync_request`, `resync_replay`, `snapshot`, `asset_manifest`, `asset_chunk`,
`asset_ack` and `keepalive`.

The frame format is a network format, not a project file (`docs/formats/collab-session-log.md`
documents the only new frozen project format, `collab-session-log` v1).

### Admission, resync pacing and keepalive

- **Admission:** the first decrypted frame must be `hello` carrying the nonce of an accepted
  presence join from the same machine IP; otherwise the host sends `result` with
  `collab_unknown_participant` and closes the channel. Every later request must name the bound
  participant id (`collab_participant_mismatch`).
- **Paced resync and backpressure:** snapshots and replay answers are paced within half of the
  8 MiB per-channel send buffer (`SEND_BUFFER / 2`), and oversized commits or compensating edits
  exceeding the frame budget are refused `collab_frame_too_large` before mutating world state.
- **Keepalive:** each side sends `keepalive` after 5 s idle; 15 s of silence closes the channel
  (`collab_timeout`). The host applies at most 32 requests per channel per step and closes a
  stalled peer with `collab_slow_consumer`.

## Error codes

All codes are lowercase ASCII, digits and `_`. Codes shared with presence keep the meaning
[the presence page](collaboration.md) gives them.

| Code | Meaning and recovery |
|---|---|
| `collab_unknown_participant` | The `hello` nonce is not a currently accepted participant from this machine, that participant already has a channel, or the participant id is unknown. Refresh participants or rejoin. |
| `collab_participant_mismatch` | The request names a participant id other than the channel's binding. Send your own id (from `welcome`). |
| `collab_stale_epoch` | The session epoch moved on; `data.epoch` is the current one. Resync, then rebuild the request. |
| `collab_stale_revision` | The edit was built against older revisions; `data.level` and `data.entities` are the current ones. Refresh and re-apply. |
| `collab_target_gone` | A target entity no longer exists (`data.entity`). Refresh the selection. |
| `collab_too_many_targets` | More than 256 affected GUIDs. Split the edit. |
| `collab_too_many_locks` | The participant would hold more than 10,000 leases/claims. Release unneeded leases. |
| `collab_locked` | Another participant holds a lease on a required entity (`data.holder`, `data.key`). Wait or coordinate lease release. |
| `collab_not_held` | Releasing an unheld lease, or attempting to undo another author's commit. |
| `collab_undo_conflict` | The commit to undo was superseded by a later commit, already undone, or evicted from history (`data.entities`, `data.level`). |
| `collab_cross_document` | The request names another project or level (`data.document`). Edit one level per request. |
| `collab_schema_mismatch` | A malformed frame, unknown method/params, or incomplete `affected` list. |
| `collab_scope` | The participant lacks the required capability (`edit`, `assets_read` or `assets_write`, named in `data.required` for asset actions). Ask the host to grant it. |
| `collab_frame_too_large` | A frame, commit or compensating edit exceeds the 1 MiB budget, or the stream ended mid-frame. |
| `collab_slow_consumer` | The participant stopped reading and the 8 MiB send buffer filled. Rejoin. |
| `collab_no_edit_channel` | No live edit channel is open, or the channel port could not be bound/reached. |
| `collab_timeout` | 15 s without a frame on the edit channel. |
| `collab_host_left` | The host ended the session. |
| `collab_gone` | The channel connection closed before a queued action finished. |
| `collab_host_key_changed` | The host presented a static Noise key that differs from the pin in `.regia/collab/known_hosts.ron` (`data.address`, `data.pinned_fingerprint`, `data.presented_fingerprint`). Confirm with the host, then remove the old pin and rejoin. |
| `collab_export_off` | `editor.collab_export_log {}` was called while export is disabled. Pass `"enabled": true`. |
| `collab_no_project` | No project is open for `.regia/collab/` storage. Open a project first. |
| `collab_io` | A key, pin, asset or export file could not be read or written. Check permissions and disk space. |
| `collab_asset_too_large` | Asset exceeds 2 GiB, chunk exceeds 512 KiB, or staging exceeds the 64 MiB per-participant budget. |
| `collab_asset_corrupt` | Pushed or pulled asset failed size or BLAKE3 verification; partial staging was discarded. |
| `collab_asset_stale` | `base_counter` does not match the current manifest counter. Refresh the manifest. |
| `collab_asset_locked` | Another participant holds the claim on that asset path. |
| `collab_asset_not_claimed` | Pushing an asset without holding its path claim first. |
| `collab_asset_out_of_root` | Path escapes `assets/` or `config/`, traverses `..`, targets a symlink or names a `.meta` file as a base path. |
| `collab_asset_manifest_full` | Asset manifest reached its entry limit. |
| `collab_asset_bad_params` | Invalid asset action/parameters or unsupported client-sent asset frame. |
| `collab_archive_missing` | No archive file exists for that epoch under `.regia/collab/sessions/`. |
| `collab_archive_invalid` | Archive is not UTF-8, is a symlink, has an unsupported version/kind, mismatched epoch/row count, or exceeds 16,384 rows. |
| `collab_archive_too_large` | Archive file exceeds 64 MiB. |
| `collab_archive_closed` | `editor.collab_archive { "action": "rows" }` was called with no archive open. |

## What this does not protect

The edit channel is admitted and Noise-encrypted on the LAN, not anonymous: an accepted participant
is trusted with every edit its granted scope allows, and the host sees and commits every edit.
Presence UDP datagrams (cameras and selections) remain unencrypted on the LAN. There is no
protection against compromise of the host machine itself.

<!-- example-calls (ADR-12468) -->
## Example calls

```json
editor.collab_host {"action": "start", "address": "<lan-host>", "name": "Host"}
editor.collab_join {"address": "<lan-host>", "name": "Guest"}
editor.collab_edit_scope {"participant": 2, "capabilities": ["observe", "edit"]}
editor.collab_host {"action": "accept", "participant": 2}
editor.collab_participants {}
editor.collab_jump {"participant": 2}
editor.collab_lock {"action": "acquire", "entities": ["00000000-0000-0000-0000-000000000042"]}
editor.collab_locks {}
editor.collab_log {"from": 1, "count": 64}
editor.collab_resync {}
editor.collab_export_log {"enabled": true}
editor.collab_assets {"action": "status"}
editor.collab_archive {"action": "list"}
editor.collab_leave {}
```
