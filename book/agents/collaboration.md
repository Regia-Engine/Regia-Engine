# Editor collaboration presence

Collaboration is off by default. Open **Collaboration** through the command palette
(`editor.command { "run": "window.collaboration" }`). Tab reaches its named fields and
buttons; Enter/Space activates buttons. UI scale and theme tokens apply.
Closing the window keeps the session active; use Leave to end it. This is a trusted
LAN feature: names are self-reported and UDP presence traffic is unencrypted. The UDP presence
layer carries cameras and selections only; level edits, scopes, entity leases and asset claims
replicate over the accompanying Noise-encrypted TCP edit channel described in
[Live co-editing: the edit channel](co-editing.md). Graph documents remain single-user.

## Host, join, accept, leave

- `editor.collab_host { "action": "start", "address": "<lan-host>", "name": "Avery" }`
  binds a nonblocking UDP presence socket. `action` defaults to `start`; `address` and `name`
  are required for start. An explicit loopback address and port `0` are useful for local tests;
  the response's `address` reports the allocated port. No DNS, discovery or relay is used.
- `editor.collab_join { "address": "<lan-host>", "name": "Morgan" }` requests entry.
  The result is `joining`; it is not acceptance. The host sees a pending request on its next
  presence tick. The joiner sees no roster, cameras or selections yet.
- `editor.collab_participants {}` reads `state`, `address`, `self_id`, `participants`, `pending`,
  `error` and traffic counters. Each participant has `id`, `name`, `color` (theme-token slot),
  and `presence` (`camera`, `selection` of stable scene GUIDs). Pending rows have `id`, `name`
  and `address` only. No secret join nonce is exposed.
- `editor.collab_host { "action": "accept", "participant": 2 }` explicitly accepts that
  pending user. `action: "reject"` refuses the pending user. Only the local host can do either.
- `editor.collab_leave {}` closes the local socket and clears indicators immediately. Accepted
  peers learn departure on the next snapshot, or expire it after five seconds of silence if the
  leave packet was lost. Host departure ends the session. A new join always needs acceptance.
  A new join from the same address as a pending or rejected request replaces that request with a
  new pending id; an accepted participant's address ignores other join requests until it leaves.

Participant ids are local to one host session, not accounts. Theme color slots resolve through
local theme tokens, and names accompany the dots. Duplicate names are disambiguated by ids.
The Outliner and viewport resolve selection GUIDs locally; absent GUIDs draw nothing. Main
viewport camera gizmos and remote selection silhouettes share the existing **Outline** switch;
game view hides them. A participant's selection never becomes your local selection.

## Jump

`editor.collab_jump { "participant": 2 }` copies that accepted remote participant's main active
viewport camera pose and view kind to your main active viewport. It cancels that viewport's
pending camera ease and preserves your fly speed. It does not copy selection, edit entities,
change undo history, or keep following later camera movement. A departed or pending id cannot
be jumped to. Independent additional viewport windows are not published in this wave.

## Follow

`editor.collab_follow` keeps the active viewport on a camera until you move it, press Esc, or stop.

- `editor.collab_follow { "participant": 2 }` copies that accepted remote participant's camera, then keeps copying it on later presence updates. The same camera path as Jump is used. No new network message is sent.
- `editor.collab_follow { "agent": true }` frames the agent focus marker (set it with `editor.agent_focus` first). See [Agent focus and changes](agent-presence.md).
- `editor.collab_follow { "stop": true }` stops following. Pass exactly one of `participant`, `agent` or `stop`.

The result is `{ applied: false, following, participant }`. `following` is `agent`, `participant` or `off`. `participant` is the id while a person is followed, and null otherwise. `applied` is false, so the call does not enter `agent.changes`. It still needs `edit_scene` because it writes the viewport camera, the same way Jump does.

Moving the camera, pressing Esc while follow is on, or a participant who is no longer accepted stops follow. Jump still copies one pose and does not keep following.

## Design limits

The UDP presence layer carries cameras and selections only (ADR-7842, ADR-10216). Level
edits travel over the separate TCP edit channel ([Live co-editing: the edit channel](co-editing.md)).
These presence-layer limits still apply:

- No presence-datagram encryption and no account identity: names are self-reported and UDP presence datagrams stay plain on a trusted LAN (the accompanying TCP edit channel is Noise `NX` encrypted with TOFU host pinning).
- No discovery, relay or reconnect: you give the host's address, and a lost session is joined again by hand.
- Only the main viewport's active pane is shared; a selection snapshot holds at most 64 entities.
- A presence stall of more than five seconds ends the session.

## Contract and limits

All six methods are editor extensions. `editor.collab_participants` needs `read`; host, join,
leave, jump and follow need `edit_scene`. They return `applied: false` (no scene edit) and do not enter the scene change log or undo history.
Session controls are mutating calls for rate limiting; the participant query is read-only.
Read calls do not pump the network. GUI and headless loops pump it independently, at most
10 times/second (one update per 100 ms, no catch-up bursts), up to 32 incoming datagrams/update.
The host supports eight accepted participants including itself and seven pending/rejected
requests. Names are 1–64 UTF-8 bytes without control characters, selection snapshots hold at
most 64 GUIDs, and a datagram is capped at 60 KiB. Invalid, oversized, stale, wrong-session and
unaccepted presence packets are ignored. The transport is lossy: newer complete snapshots
replace older ones. There is no scene edit or arbitrary dispatch method on the LAN socket.

Error codes (`data.code`):

| Code | Meaning and recovery |
|---|---|
| `collab_bad_params` | Wrong parameter type, unknown action/field, invalid name or id. Use the schema. |
| `collab_bad_address` | Supply a numeric private, link-local or loopback IP and port; joining needs a nonzero port. |
| `collab_busy` | Already hosting/joining/joined. Leave before starting another session. |
| `collab_io` | Socket bind/setup failed. Check the address, port and firewall. |
| `collab_not_host` | Acceptance/rejection is only available in the host editor. |
| `collab_not_pending` | That id is no longer pending. Refresh the list. |
| `collab_full` | Eight accepted participants already occupy the session. |
| `collab_unknown_participant` | Jump requires a currently accepted remote id. |
| `follow_unknown_participant` | Follow requires a currently accepted remote id. Refresh the list. |
| `follow_bad_params` | Pass exactly one of `participant`, `agent` or `stop`, with the types above. Set a focus before `agent: true`. |

Transport status errors (returned in `error`, not RPC failures): `collab_rejected`,
`collab_timeout`, `collab_host_left`, `collab_io`. Join rejection arrives on a later tick.
Full capacity is reported to the host when accepting; the joiner stays pending until a slot
opens or the host rejects it. A five-second timeout clears every stale indicator and closes the client. Each update reads
queued packets before it judges silence, so a local stall shorter than the timeout keeps the session.
Leave is idempotent. No reconnect is automatic.

## Verification

`cargo test -p regia_editor --lib collab` checks two independent worlds over a deterministic
loopback transport: admission, camera/selection convergence in three eligible ticks, a third
user pending until accepted, jump, leaving, loss, ordering, validation, bounded updates,
theme-based indicators and keyboard operation. The dispatcher integration test uses real
loopback sockets and `regia_agent` request/reply dispatch. No GPU or golden is needed.

For host-ordered level edit replication, scopes, leases, Noise encryption, asset replication and
offline session archives over the edit channel, see
[Live co-editing: the edit channel](co-editing.md): `editor.collab_edit_scope`,
`editor.collab_lock`, `editor.collab_locks`, `editor.collab_log`, `editor.collab_resync`,
`editor.collab_export_log`, `editor.collab_assets` and `editor.collab_archive`. Besides the
presence codes above, those methods refuse with `collab_no_edit_channel`, `collab_locked`,
`collab_not_held`, `collab_scope`, `collab_target_gone`, `collab_too_many_locks`,
`collab_too_many_targets`, `collab_export_off`, `collab_no_project`, `collab_host_key_changed`,
the asset codes `collab_asset_too_large`, `collab_asset_corrupt`, `collab_asset_stale`,
`collab_asset_locked`, `collab_asset_not_claimed`, `collab_asset_out_of_root`,
`collab_asset_manifest_full` and `collab_asset_bad_params`, and the session-archive codes
`collab_archive_missing`, `collab_archive_invalid`, `collab_archive_too_large` and
`collab_archive_closed`. The co-editing page lists every code with its recovery.

When selections overlap, the remote silhouette's outer ring alternates participant colors;
the local selection keeps its inner outline. This preserves both local and remote indicators.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.collab_host
editor.collab_join {"address": "<address>", "name": "<name>"}
editor.collab_jump {"participant": 1}
editor.collab_follow {"participant": 1}
editor.collab_leave
editor.collab_participants
```

A host requested at port 0 reserves both presence UDP and edit-channel TCP before returning
its address. Leaving before the first tick releases both sockets. Edit-channel connects use
the same bounded timeout for loopback and other numeric addresses; an unreachable channel
still ends with `collab_no_edit_channel`.

Port-0 hosting preserves IPv6 scope and flow information when assigning the shared TCP/UDP port.
