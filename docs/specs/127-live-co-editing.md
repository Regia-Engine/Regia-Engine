# 127 — Live co-editing beyond LAN presence

Status: spec (ADR-10314, proposed). Plan: v0.8 area F, item E-16 / P-333 (project decision 4, needed by
12-09; the plan's default parks it, Appendix A). Known-issue item KI-ED-118 tracks the gap. Builds on the
v0.6.0 LAN presence wave (ADR-7842, `specs/19` "LAN collaboration presence"): that wave carries cameras,
selections and jumps only. Build changes: `v08-coedit-stream-core` (8185), `v08-coedit-locks-conflicts`
(8186), `v08-coedit-crypto-access` (8187), `v08-coedit-asset-repl` (8188), `v08-coedit-agent-soak`
(8189). Crates: `regia_editor` (all five), `regia_net` (crypto reuse, 8187), `regia_agent` (dispatch
integration, 8185 and 8187), `regia_asset_pipeline` (live-cooker hand-off, 8188).

Two or more editors work in the same project at the same time: each participant sees the others' edits
arrive as committed commands, can edit anything not leased by someone else, and can pull and push source
assets — over an encrypted, explicitly admitted session on a LAN the participants already trust to share
a room. "Beyond LAN presence" means more than presence; it does not mean past the LAN: no relay, no
discovery, no internet service, no account (§ 1). The design keeps the host-serialized pessimistic model
ADR-7842 sketched for its later wave and makes it the whole contract: there is no operational transform
and no CRDT in v0.8 (§ 7).

## 1. Goals and non-goals

Goals, all in v0.8 (each gated on the maintainers' decision-4 answer; the plan's default parks the item):

1. Edit replication over the undo/command stream: a participant's structural edits travel as validated
   requests, commit on the host through the ordinary dispatch and undo stack, and broadcast to every
   participant as the command that committed (§ 6).
2. Conflict rules that a person can predict: per-entity leases, per-entity revisions, atomic
   all-or-nothing transactions, compensating undo, no last-writer wins (§ 7).
3. Asset replication: source assets and their `.meta` move between participants under claims, with the
   host's import and live-cook pipeline doing the work (§ 9).
4. Encryption and access control: the edit/asset channel is always Noise-encrypted, the host has a
   pinnable static key, and every remote request passes the existing permission checks, scopes, rate
   limits and audit log before it can touch anything (§ 5, § 8).
5. The agent surface: the existing `editor.*` edit methods work unchanged in a session (they become
   remote requests), plus session, lease, log, resync and asset methods, with lowercase error codes and
   a book page (§ 12).
6. Deterministic tests: a loopback harness with virtual time proves interleavings, refusals, gap
   recovery, resync equality and host loss without a network or a clock (§ 13).

Non-goals in v0.8 (§ 16 has the full list): internet play, relays, NAT traversal or discovery (the
session stays numeric-LAN-address, like presence); automatic host promotion or migration; concurrent
editing of one entity by two authors (leases exist to prevent it, § 7); merging or transforming
concurrent edits (no OT/CRDT); graph documents (spec 67 § 10 stays single-user); cooked-output
replication (each machine cooks locally; Android fast iterate is P-300's item); voice or chat;
presence-datagram encryption (§ 8.1); cross-project sessions; extension installs, builds and arbitrary
filesystem operations (excluded in ADR-7842 and still excluded).

## 2. Terms

- **Session**: one host plus accepted participants, identified by a host-chosen 64-bit **session
  epoch** (reused from the presence wave; a new host session is a new epoch).
- **Participant**: an accepted editor process. The host is participant 0 and always has every
  capability.
- **Presence datagram**: the replaceable UDP camera/selection snapshot of the presence wave
  (`specs/19`, ADR-7842). Unchanged by this spec.
- **Edit channel**: the new reliable, ordered, encrypted, framed session channel that carries edit
  requests, committed-command broadcasts, lease and scope messages, and asset transfer (§ 4).
- **Edit request**: one agent-protocol method call plus a request envelope, submitted by a
  participant, committed (or refused) by the host (§ 6.2).
- **Committed command**: the host-broadcast record of one applied edit: epoch, sequence, author,
  command payload, affected entities, resulting revisions (§ 6.5).
- **Lease**: the host's per-entity soft lock: a holder (participant id) and a time-to-live refreshed
  by heartbeats (§ 7.2). The presence wave's "soft locks" sketch, made concrete.
- **Revision**: a per-entity monotonic `u64` the host advances on every commit touching the entity
  (§ 7.3). A **level revision** covers level-scoped state.
- **Claim**: the asset-path equivalent of a lease, for asset writes (§ 9.3).
- **Scope**: a participant's capability set (`observe`, `edit`, `assets_read`, `assets_write`), granted
  at acceptance and changeable only by the host (§ 5).
- **Resync**: recovering a participant whose applied sequence has a gap it cannot fill from the
  replay buffer, by sending a world snapshot (§ 6.6).

## 3. Session model

A co-editing session is the presence session plus an edit channel; there is no separate join flow.

- Hosting and joining keep the presence rules (`specs/19`): off by default, explicit numeric LAN
  address, no discovery, one explicit acceptance per endpoint and nonce, pending joiners see nothing,
  the host assigns participant ids and color slots, host loss ends the session, no automatic
  reconnect. A participant rejected at admission has no edit channel, exactly as it has no presence:
  the edit channel's `hello` must present the accepted join's nonce, validated against the presence
  admission table (§ 4.2).
- The host opens the edit channel's listen port at Host time; the port is reported in the
  `editor.collab_participants` response beside the presence address. Both ports must be reachable on
  the LAN; the joiner refuses a session whose edit channel cannot be reached (`collab_no_edit_channel`)
  so a half-session never silently degrades to presence-only editing lies.
- The roster, heartbeats and expiry follow the presence wave (five seconds of silence expires a peer's
  presence). The edit channel has its own keepalive (§ 4.3); a participant whose edit channel dies but
  whose presence continues is shown as *observer* (its scope collapses to `observe`) until the channel
  is re-established by a new join and acceptance — leases it held expire on the disconnect rule
  (§ 7.6).
- The session ends when the host leaves, when the last participant leaves, or on host edit-channel
  death. Committed work is never rolled back by any of these (§ 7.6).

## 4. The edit channel

### 4.1 Transport

One TCP connection per participant to the host's edit-channel port, over the same numeric LAN address
as presence. TCP is chosen over re-implementing reliability on UDP: edit traffic is low-rate and
latency-tolerant (a whole gesture replicates once, § 6.4), ordering is required, and the presence
datagrams remain the only latency-sensitive path. The socket is nonblocking from the session pump's
side (the pump polls it with the presence tick; no thread is spawned).

Frames are length-prefixed (u32 big-endian), at most `MAX_FRAME` = 1 MiB; a larger or partial length
closes the channel with `collab_frame_too_large`. Frame bodies are Noise ciphertext records (§ 8.2)
whose plaintext is one JSON object, `deny_unknown_fields`, versioned by a `v` field (`1` in v0.8).
The cap is budgeted for the largest single payload a frame carries, the asset chunk: its 512 KiB of
payload (§ 9.2) travels base64-wrapped (699,052 characters, ≈ 683 KiB) inside the JSON envelope —
length prefix, Noise record tag and counter included — leaving ≈ 341 KiB of the cap for the envelope
fields; every other frame kind is smaller. Bulk answers that can outgrow one frame — a resync replay
and a world snapshot (§ 6.6) — are split across several frames of this same budget, never sent as
one oversized frame.

### 4.2 Frame kinds

| Kind | Direction | Meaning |
|---|---|---|
| `hello` | client → host | epoch guess, last applied sequence of that epoch, requested capabilities, the join nonce of the accepted presence join |
| `welcome` | host → client | accepted epoch, participant id, current sequence, scope, lease table digest — sent only to a validated admission binding |
| `request` | client → host | one edit request (§ 6.2) |
| `result` | host → client | the recorded outcome of a request (success payload or refusal code) |
| `commit` | host → all | one committed command (§ 6.5) |
| `lease` | host → all | lease grant, release, expiry; claim messages use the same kind with a path |
| `scope` | host → client | a scope change (grant or downgrade, § 5.3) |
| `resync_request` | client → host | ask for everything after a sequence |
| `resync_replay` | host → client | replay-buffer rows answering a resync_request |
| `snapshot` | host → client | a full world snapshot when the buffer cannot (§ 6.6) |
| `asset_manifest` / `asset_chunk` / `asset_ack` | both | asset replication (§ 9) |
| `keepalive` | both | empty, keeps the channel and the leases alive |

The `hello` frame is the channel's admission binding, not a second join. It carries the join nonce
of the client's accepted presence join, and the host validates the pair (channel peer address,
nonce) against the presence admission table — the same table that binds a name and id to an
endpoint and nonce (`specs/19`) — before anything else on the channel. A nonce that is unknown,
pending, rejected or expired, or one whose accepted endpoint is not this channel's peer address, is
refused: no `welcome`, the refusal travels as a `result` frame with a null `request_id`, and the
channel closes. The refusal code is `collab_unknown_participant`, the presence page's code — the
rule is the same one that page states (a currently accepted participant is required), applied at the
channel door. `welcome` is sent only to a validated binding and names the participant id bound at
acceptance; from then on the channel *is* that participant: every `request` on it must carry exactly
that id (§ 6.2), and one that names any other id is refused whole with `collab_participant_mismatch`
before dedup or any other pipeline step (§ 6.3). There is no second door around the presence table:
admission is the security boundary (§ 8.4, ADR-10314), and it is enforced here, not assumed. The
check runs on the first plaintext frame after the Noise handshake (§ 8.2) and does not depend on the
crypto layer.

### 4.3 Timeouts and bounds

The channel sends a `keepalive` when nothing else was sent for 5 s; 15 s of silence closes it (the
presence five-second rule still governs the roster). The host bounds per-participant work as it bounds
presence: at most 32 requests applied per pump tick, at most 4 MiB of asset chunks per pump tick
(eight 512 KiB chunks, § 9.2), and a bounded send buffer (8 MiB) — a participant that stops reading
is slowed, never drops frames silently; when the buffer is full the host closes that channel with
`collab_slow_consumer`.

## 5. Access control

### 5.1 Scopes

Acceptance grants a scope from four capabilities:

| Capability | Allows |
|---|---|
| `observe` | presence (the v0.6 wave) plus receiving commits, the session log and asset manifests |
| `edit` | submitting edit requests on entities (implies `observe`) |
| `assets_read` | pulling assets and their `.meta` (§ 9) |
| `assets_write` | pushing assets and their `.meta`, under a claim |

The host has all four always. The default acceptance dialog offers `observe`; the host edits the row
before accepting. A scope is per-session; nothing persists between sessions.

### 5.2 What a scope is not

A scope is not a permission bypass. Every `request` frame carries an agent-protocol method call, and
the host runs it through the ordinary dispatcher: the project's permission profile (`.regia/agent.toml`),
method allowlists, the rate limit and per-call timeouts of `specs/23` § 5, unchanged. The audit log
row's `client` is `coedit/<participant id>/<name>`. A method outside the participant's scope is refused
before dispatch (`collab_scope`); a method inside the scope but outside the project's permissions is
refused by the dispatcher with its ordinary code. Remote dispatch is therefore never wider than local
agent dispatch, and the audit trail is the same one the Activity panel shows (`specs/19`,
"Review notes and Activity").

### 5.3 Changing and revoking

Only the host changes a scope (`scope` frame; `editor.collab_edit_scope` on the host). A downgrade
takes effect for requests not yet admitted to the apply stage; queued requests are refused with
`collab_scope`. Revoking `edit` does not expire the participant's leases early — they run out under the
disconnect rule's grace (§ 7.6), which keeps a downgrade from destroying another author's in-flight
undo.

## 6. Edit replication over the undo/command stream

### 6.1 What replicates

The replicating unit is the structural edit set the agent already owns (`regia_editor` `undo_agent`:
`editor.set_property`, `editor.spawn`, `editor.delete`, `editor.reparent`, `editor.duplicate`,
`editor.add_component`, `editor.remove_component`, and transform edits as `set_property` on
`Transform`). Inspector edits, outliner edits and agent calls all become the same requests: the local
call sites do not fork. The host applies each committed request through the same `EditorCommand`
path a local edit uses — one undo entry per request, `CommandGroup` when a request needs several
commands — so the host's undo stack and the Activity panel see remote edits exactly as they see local
ones.

### 6.2 The request envelope

```json
{
  "v": 1, "kind": "request", "epoch": 7, "request_id": "b3c1…", "participant": 3,
  "document": { "project": "<project id>", "level": "<level id>" },
  "base": { "level": 41, "entities": { "<guid>": 12 } },
  "affected": ["<guid>"],
  "method": "editor.reparent",
  "params": { }
}
```

- `request_id` is a random 128-bit hex string minted by the participant; the host caches
  `(participant, request_id) → recorded result` (bounded, 4,096 entries per participant, LRU) and
  answers a duplicate with the recorded result without re-applying (idempotent retry).
- `participant` must be the id the channel's `hello` admission binding resolved to (§ 4.2); a
  request naming any other participant — editing as someone else — is refused whole with
  `collab_participant_mismatch` before dedup or any other step (§ 6.3).
- `base` carries the revisions the participant built the edit against (§ 7.3).
- `affected` lists every entity GUID the edit touches, computed by the same call site that builds the
  command (the lock sets of § 7.4). At most 256 GUIDs; more is `collab_too_many_targets`.
- One document per request: a request that would touch a second level, a prefab source or an asset is
  refused whole (`collab_cross_document`), keeping ADR-7842's exclusion of cross-document operations.

### 6.3 Host pipeline

One pass, in order, all before any mutation:

1. Authenticate (decrypt, counter, replay window — § 8.2), then the admission binding: the
   request's `participant` must equal the id the channel's `hello` bound (§ 4.2); any other id is
   `collab_participant_mismatch`, refused before everything else.
2. Dedup on `(participant, request_id)`; a hit returns the recorded result.
3. Check epoch; a stale epoch is `collab_stale_epoch` (the client resyncs).
4. Check the capability the method requires — edit methods → `edit`; `collab_assets` pull →
   `assets_read` and push → `assets_write`; `collab_lock` acquire/release → `edit` (leases serve
   editing); session reads (`participants`, `locks`, `log`, `resync`, `assets` status/manifest) →
   `observe` — then the method against the project's permissions through ordinary dispatch
   admission; refusals carry the dispatcher's own code.
5. Validate the payload against the current world: schema (`collab_schema_mismatch`), targets exist
   (`collab_target_gone`), `base` revisions match (`collab_stale_revision`, answered with the current
   revisions so the client can refresh and re-submit).
6. Acquire leases on `affected` (plus the lock sets of § 7.4), atomically, in GUID order
   (`collab_locked`, naming one blocking entity and holder).
7. Build the `EditorCommand` group and apply it through the undo stack.

On success the host bumps the touched entities' revisions, assigns the commit sequence, appends the
commit to the session log and replay buffer, and broadcasts the `commit` frame to every participant
(including the author). On any failure nothing is applied, no lease is kept, and the refusal
(`result` frame) carries the code and the data the client needs to recover. There is no partial
commit, ever.

### 6.4 Gestures coalesce; nothing streams

A drag, slider scrub or camera-fed transform is one local `TransformGesture` merge in the undo stack
today; a session replicates the *coalesced* result once, at gesture end, as a single request.
Intermediate values never leave the participant. A property the author is editing is covered by the
lease acquired at gesture start (the viewport acquires on first manipulation, releases on idle of 10 s
or explicit release), which is why two authors never fight over one slider.

### 6.5 The commit frame and the session log

```json
{
  "v": 1, "kind": "commit", "epoch": 7, "seq": 412, "author": 3, "request_id": "b3c1…",
  "document": { "level": "<level id>" },
  "command": { "type": "reparent", "…": "the encoded command" },
  "affected": ["<guid>"], "revisions": { "<guid>": 13 }, "level_revision": 42,
  "undo_of": null
}
```

`seq` is strictly increasing per epoch with no holes the host created. Every participant applies
commits in `seq` order through its own undo stack as **remote entries** (author id recorded, entry
labeled in the Undo History panel), so a participant's world converges by construction: everyone
applies the same commands in the same order. `undo_of` names the request a compensating command
reverts (§ 7.5). The session log the UI and `editor.collab_log` show is this stream: seq, author,
method, affected, outcome.

### 6.6 Gaps and resync

A participant that notices a missing `seq` (or receives `welcome` naming a sequence ahead of its own)
pauses application — edits queue, the UI shows *syncing*, presence keeps running — and sends
`resync_request { after }`. The host answers from the in-memory replay buffer (last 4,096 commits or
32 MiB, whichever fills first; the buffer holds encoded commands only), in as many `resync_replay`
frames as the § 4.1 frame budget needs. If the gap is older than the buffer, the host sends the
snapshot instead, split across `snapshot` frames as the § 4.1 budget requires: the level snapshot
the editor already produces (`snapshot_scene`), plus entity revisions, the lease table, the current
sequence and the project's asset manifest digest. The participant rebuilds its edit world from the
snapshot (its undo stack is
cleared — remote history beyond the buffer is not recoverable, by design, and the Undo History panel
says so). Replay, not reconciliation: correctness comes from order, not from merging.

### 6.7 What still does not replicate

Graph documents (spec 67 § 10: single-user, unchanged), UI documents and other asset-like files are
asset replication's concern (§ 9), not command replication's. Play-in-editor state, simulation and
preview are never session state. The host's editor preferences, layouts and keymaps are local.

## 7. Conflict rules

### 7.1 The model

Host-serialized pessimistic locking, exactly the shape ADR-7842 reserved: one committer (the host),
per-entity leases with time-to-live, revision preconditions on every request, atomic transactions,
compensating undo. No optimistic application, no last-writer wins, no merging of concurrent edits to
one entity, no lock stealing. If the rules refuse an edit, the editor tells the author who holds the
entity and what revision it is at; recovery is always "refresh and re-apply", never "force".

### 7.2 Leases

- Key: entity GUID. Value: holder participant id, granted-at and last-refresh sequence, TTL.
- TTL is 30 s, refreshed by any `keepalive`, request or lease refresh from the holder; expiry is judged
  on pump steps (virtual time in tests, § 13), never a per-lease timer thread.
- Explicit acquire/release via `editor.collab_lock`; implicit acquire inside the request pipeline
  (§ 6.3 step 6) and at gesture start (§ 6.4). A lease held by the author is kept across their
  consecutive edits; an idle-held lease from a gesture releases after 10 s of no manipulation.
- At most 10,000 leases per participant; the 10,001st acquire is `collab_too_many_locks`.

### 7.3 Revisions

Every persistent entity carries a session revision (kept beside the entity's level state for the
session's lifetime; it is not saved into the level file — § 11). The host advances it on each commit
touching the entity; the level revision advances on spawn/despawn/reparent and level-scoped edits. A
request's `base` must name the host's current revision for every entity in `affected` and for the
level when structural; the mismatch refusal returns the current values. Revisions make a stale author
fail loudly even where a lease expired and was quietly re-acquired.

### 7.4 Lock sets (what an edit must hold)

| Operation | Leases acquired |
|---|---|
| `set_property` | the target entity |
| `add_component` / `remove_component` | the target entity |
| `spawn` | none (host assigns GUIDs; the request may propose client GUIDs for idempotent retry, and the host returns the mapping) |
| `delete` | the whole subtree, by GUID, plus the parent |
| `reparent` | the child (subtree for recursive reparent), old parent, new parent |
| `duplicate` | the source subtree, plus the parent of the copies |

Acquisition is all-or-nothing in sorted GUID order (the deadlock-free order); one blocked entity
refuses the whole request. Spawned entities' first lease is the author's.

### 7.5 Undo and redo

Undo is a compensating command, not a stack pop. The author of a committed operation may undo it by
submitting the revert request the editor builds from the command's own `revert` data (the same payload
`EditorCommand::revert` uses), subject to every rule above: leases, revisions, atomicity. Intervening
commits by anyone to the same entities make the precondition fail (`collab_stale_revision`) — the
Undo History panel marks the entry *no longer undoable* and keeps it visible. Any participant may undo
only its own commits; the host may undo its own; nobody undoes someone else's work. Redo is the same
rule one step further (a redo is a new request). The local Ctrl+Z binding, when the top of the local
stack is a remote entry authored by someone else, does nothing but explain why (status hint, no
dialog).

### 7.6 Disconnect, expiry, host loss

- A participant's leases survive a short presence blip that does not kill its edit channel. When the
  edit channel dies (or the participant leaves), its leases run out after a 15 s grace — long enough
  for the author to rejoin and re-acquire what they still need, short enough that a dead author does
  not block the room; the grace is pump-stepped, not wall-clocked. Leases are never re-attached
  across a rejoin: presence assigns a rejoining editor a new participant id (`specs/19`), so the
  grace only keeps the entities briefly reserved; the new identity acquires its own leases, and
  revisions (not leases) bring it back up to date.
- Committed work is never rolled back on any disconnect (ADR-7842's rule, kept).
- Host loss ends the session everywhere: participants keep their last converged world, save it as a
  local level copy if they choose, and there is no promotion, election or takeover in v0.8. The
  session log export (§ 11) is each machine's record of what committed.

### 7.7 Refusal catalogue

`collab_locked`, `collab_stale_revision`, `collab_stale_epoch`, `collab_target_gone`,
`collab_too_many_targets`, `collab_too_many_locks`, `collab_cross_document`, `collab_schema_mismatch`,
`collab_scope`, `collab_not_held` (releasing or undoing what the author does not hold),
`collab_undo_conflict` (an undo whose target moved on), `collab_gone` (the author left mid-request),
`collab_participant_mismatch` (a request naming an id other than the channel's admission binding,
§ 4.2), `collab_slow_consumer`, `collab_frame_too_large`, `collab_no_edit_channel`,
`collab_host_key_changed`, `collab_asset_*` (§ 9.6). `collab_busy`, `collab_bad_params`,
`collab_bad_address`, `collab_not_host` and `collab_unknown_participant` are shared with the presence
page (`book/agents/collaboration.md`) and keep those meanings — `collab_unknown_participant` also
refuses an edit-channel `hello` whose nonce does not name a currently accepted participant bound to
that endpoint (§ 4.2), which is that page's own rule (a currently accepted participant is required)
applied at the channel door. All lowercase ASCII, digits and `_`, all on the book page (§ 12); no
code is given a second meaning.

## 8. Encryption

### 8.1 What is encrypted

The edit channel always encrypts: it carries project content and authorship, so there is no plaintext
mode and no configuration that turns it off. The presence datagrams stay as the presence wave built
them (replaceable, unencrypted, camera/selection/name only) — camera poses leak nothing a window
over the shoulder would not, and folding them into the encrypted channel would cost the lossy path
its replaceability; § 20 asks the owner to confirm leaving them alone.

### 8.2 The channel's crypto

The Noise Protocol Framework suite the net stack already uses (`regia_net::crypto`, ADR-1901):
X25519, ChaCha20-Poly1305, BLAKE2s, via the existing `snow` dependency — no new external dependency,
and the editor gains a reviewed crypto path instead of a second one. The handshake is Noise `NX`
(the net stack's `NOISE_PATTERN`): the joiner learns the host's static key on connect and can pin it
(§ 8.3). Records carry a 64-bit counter with a sliding replay window checked before decryption (the
net stack's `SecureLink` discipline, ADR-2416's rekey epochs after bounded records/bytes). The host
key never enters `Debug`, serde or the agent protocol.

### 8.3 Host identity and pinning

The host's static key persists in `.regia/collab/host.key` (a new local file, format v1: the same
shape as the net stack's `server.key` — `format_version`, hex private key, public key; § 11). The
acceptance UI on the joiner shows the host fingerprint (the first 8 hex bytes of the public key) for
the room to compare by voice. The joiner stores the pin under `.regia/collab/pins/<host address>`
on first acceptance; a later session with a different key for a pinned address is refused
(`collab_host_key_changed`) until the user clears the pin deliberately. This is trust-on-first-use
with a human-verifiable short fingerprint: on a LAN whose members can talk, it raises a
man-in-the-middle from "undetected" to "detected at the next conversation".

### 8.4 What this does not protect

A malicious host sees and edits everything (it is the committer); a participant only ever sees what
the session carries. Encryption protects the traffic on the wire, not the room: a participant the
host accepted is trusted with every asset it can pull under its scope. The session is still an
explicit-admission, mutually-present group of people (the edit channel enforces that admission
through its `hello` binding, § 4.2); there is no anonymity, no per-asset secrecy
between participants, and no protection against the host machine's own compromise. The book page
says this in the same words the net crypto page does.

## 9. Asset replication

### 9.1 Scope

Source assets under the project's primary asset root, plus their `.meta` sidecars, plus the project
config documents under `config/` (each a whole-file document: `physics.ron`, `launch_profiles.ron`
and the like — one claim per file, no structural diffing). Replicated sources land only in the
primary asset root the host declares, because the live cooker watches it; overlay roots are a
`cook_project` concern (KI-TL-006) and co-editing does not write them. Cooked output never
replicates: every machine imports and cooks locally from the same sources, which is what keeps a
participant's previews honest.

### 9.2 Transfer model

Content-addressed, chunked, pull-and-push:

- The host holds the session's **asset manifest**: every in-scope path with its BLAKE3 hash (the
  asset identity hash the pipeline already computes), size and `.meta` hash, kept in memory and
  versioned by a manifest counter announced in `welcome` and each `asset_ack`.
- A pull (`editor.collab_assets { action: "pull", path }`, or the panel's Pull) fetches the manifest
  row, then the chunks (512 KiB of payload each — the size that fits a base64-wrapped `asset_chunk`
  frame inside the § 4.1 frame budget — offset-indexed); the assembled file is verified against its
  BLAKE3, and a mismatch discards the whole file and retries once, then `collab_asset_corrupt`.
- A push uploads under a claim (§ 9.3) to a temporary name, the host verifies the hash, imports
  nothing yet, and commits by atomic rename into the asset root — the same tmp-then-rename
  discipline the editor's saves use — after which the host's normal import and live-cook pipeline
  takes over exactly as if a local editor had written the file.
- The `.meta` travels with its file (or alone, for settings-only edits); a push that changes an
  asset's import settings is a settings edit, not a re-cook order: the host's cook cache decides.
- Provenance is preserved: a pushed asset's `.meta` provenance records the participant as the client
  (`specs/23` § 5 provenance shape); the host is the committer of record.

### 9.3 Claims

Asset writes take a per-path claim (the lease's rules: holder, 30 s TTL, heartbeat refresh, explicit
release, expiry on the disconnect grace). A claim on a path blocks command edits that would rewrite
the same file (there are none in v0.8 — command edits never touch asset files — but it blocks a
second push and tells the UI who is editing the asset). Claims and leases are one table with
different keys, one bounded size, one expiry pass.

### 9.4 Bounds

Per-file cap 2 GiB (`collab_asset_too_large`); at most 64 MiB of chunks in flight per participant
(128 chunks at the 512 KiB chunk size); the manifest holds at most 65,536 rows
(`collab_asset_manifest_full`); backpressure is the § 4.3 pump budget. A participant's pull rate is
bounded by the same 4 MiB/tick pump budget (eight chunks per tick).

### 9.5 Conflicts

Two authors never write one asset (claims prevent it, as leases prevent entity conflicts). A push
whose manifest base names a stale manifest counter is `collab_asset_stale` — refresh and re-push.
The last committed content wins by order of commit, never by wall clock, and the session log records
every asset commit (author, path, hash) like every entity commit.

### 9.6 Asset error codes

`collab_asset_too_large`, `collab_asset_corrupt`, `collab_asset_stale`, `collab_asset_locked`,
`collab_asset_not_claimed`, `collab_asset_out_of_root`, `collab_asset_manifest_full`,
`collab_asset_bad_params`.

## 10. Presence, UI and indicators

Presence keeps its panel, gizmos, silhouettes and Outliner dots (`specs/19`). This wave adds to the
same panel: scope column and host controls for it; the lease view (who holds what, expiring when,
color-coded); the session log (the commit stream, filterable by author); the syncing state and its
reason; asset transfers with progress and the claim column; the host fingerprint line and the pin
state. Locked entities show the holder's color dot in the Outliner and a soft silhouette in the
viewport (the remote-selection ring's colors, reused); an entity that becomes locked under the local
selection grays its inspector fields with the holder's name. All controls keep Tab/Enter/Space
operability, theme tokens and `appearance.ui_scale`; effects stay guarded by `cumulative_frame_nr`;
every state the panels show is also readable through the agent (§ 12). The Undo History panel marks
remote entries with their author and color, marks entries that can no longer be undone (§ 7.5), and
keeps working exactly as it does locally when no session is open.

## 11. Persistence, formats and the freeze

No frozen content format changes (spec 12 § 4a): levels, prefabs, `.meta`, cooked formats and the
frozen corpus are untouched — a session writes ordinary saves from ordinary converged worlds. New
local, non-frozen state, each a small versioned file under `.regia/` (like the agent-session history
ADR-7844 was authorized to add; the build change adds the `docs/formats` page and schema fingerprint
for each):

| File | Contents | Lifetime |
|---|---|---|
| `.regia/collab/host.key` | host static X25519 key, format v1 | until the user deletes it |
| `.regia/collab/pins/<address>` | pinned host public keys, format v1 | until cleared |
| `.regia/collab/sessions/<epoch>.jsonl` | exported session log (commits and asset commits), format v1, bounded | opt-in export |

The replay buffer, lease table, manifest and request-id cache are in-memory only. The session
revision counter is session state, never saved into a level. Export of a session log is opt-in
(host toggle, off by default) and never includes asset bytes — hashes only.

## 12. Agent surface

The book page is `book/agents/co-editing.md` (the presence page keeps its own). Methods (all
`editor.*`, all also driving the UI panels; params are objects with `deny_unknown_fields`):

| Method | Who | Meaning |
|---|---|---|
| `editor.collab_participants` | any | the presence response plus `edit_channel`, `epoch`, `sequence`, `syncing`, `manifest_counter`, `host_fingerprint` (the § 8.3 8-hex fingerprint, when a session exists) and `pin_state` (whether this machine has pinned the current host address) |
| `editor.collab_edit_scope` | any read; host set | read the scope table; host sets a participant's capabilities |
| `editor.collab_lock` | any | `action: acquire \| release \| release_all`, `entities: [guid]` |
| `editor.collab_locks` | any | the lease and claim table (entity/path, holder, remaining TTL in pump steps) |
| `editor.collab_log` | any | `from`, `count` (bounded) rows of the session log |
| `editor.collab_resync` | any | force the gap/resync path |
| `editor.collab_assets` | any | `action: status \| manifest \| pull \| push \| claim \| release`, `path`, `bytes_b64` for push chunks (512 KiB of payload per chunk, § 9.2) |
| `editor.collab_export_log` | host | write the session-log export (§ 11) |

The edit methods themselves do not fork: in a session with `edit` scope, the existing
`editor.set_property` / `spawn` / `delete` / `reparent` / `duplicate` / `add_component` /
`remove_component` calls made locally on a participant are packaged as requests (the participant's
editor does this for its own UI gestures the same way), so an agent script works unmodified local or
remote, and may see the session's refusal codes above instead of local ones. Every new code is
lowercase ASCII, digits and `_`, and is listed on the book page with its recovery action; the five
codes shared with the presence wave are cross-referenced from `book/agents/collaboration.md`, not
redefined. The page also states the § 8.4 limits verbatim. Coverage: `book/COVERAGE.md` gains one
row per method inside the method table (Rule 8), and the lanes add them as they land the methods.

## 13. Determinism and testing

- A loopback harness (in-process, two or more editor worlds, the session pump driven by fixed
  virtual steps, no sockets on the network, no wall clock, no sleeps — the presence wave's
  deterministic loopback test, extended): asserts convergence digests after interleaved commits,
  every refusal of § 7.7 with its recovery data, dedup (one apply, recorded result returned twice),
  the admission binding (a `hello` with an unknown, pending, rejected, expired or wrong-endpoint
  nonce is refused `collab_unknown_participant` with no `welcome` and a closed channel; a request
  naming another participant id is `collab_participant_mismatch`, refused before dedup),
  gap-and-replay from the buffer, gap-older-than-buffer forcing snapshot resync and clearing undo,
  lease expiry at stepped TTLs including the disconnect grace, undo compensation accepted and
  refused, host loss ending the session with converged worlds kept, scope downgrade refusing queued
  requests, and the replay-buffer boundary (4,096th and 4,097th commit); the request-id cache
  boundary (§ 6.2's 4,096-entry LRU: the evicted duplicate re-applies under the revision rules,
  proving the bound); and the session-log export test (`editor.collab_export_log`: host-only,
  opt-in, hashes only, never asset bytes).
- The channel's frame codec gets a fuzz target (bounded lengths, counting allocator on every length
  field, `deny_unknown_fields` decoding, no panic on truncated/mutated input) alongside the existing
  fuzz list.
- Crypto: the host-key/pin lifecycle tested with fixed keys (no RNG dependence: key material injected
  from test fixtures), replay-window rejections at the recorded counters, and the changed-key
  refusal.
- Asset replication: chunk retry and corruption discard, claim blocking, stale-manifest refusal,
  atomic-rename visibility (no partial file ever observed by the live cooker), manifest bounds.
- No golden images, no GPU, no network hardware, no wall-clock asserts anywhere in the suite
  (counters, fixed steps, virtual time only).

## 14. Performance and observability

The session pump runs on the editor's update like the presence tick. Budgets (measured on the loopback
harness and one real two-machine LAN run, recorded in `docs/perf-log.md`; the soak lane enforces
them):

| Path | Budget |
|---|---|
| Pump tick, idle, 8 participants | ≤ 0.2 ms |
| Pump tick applying one 256-entity commit broadcast | ≤ 8 ms |
| Request round trip on LAN (submit → commit applied locally), 95th percentile | ≤ 20 ms |
| Snapshot resync, 10,000-entity level | ≤ 1.5 s, one frame hitch ≤ 100 ms |
| Asset chunk throughput | recorded, not gated, in v0.8 |

`tracing` spans (`coedit::pump`, `coedit::dispatch`, `coedit::apply`, `coedit::resync`,
`coedit::asset_chunk`) on every path that can cost over 0.1 ms; counters (requests, commits, refusals
by code, bytes, resyncs) readable via `editor.collab_participants` for the soak lanes and the field.

## 15. Platform

The editor is desktop-only (Linux, Windows; macOS a shipping platform, ADR-8821; `crates/regia_editor/src/os_input_macos.rs`), so co-editing is
desktop-only. Nothing in this spec touches runtime crates' behavior, cooked output, Android, the web
player or the viewer. The build changes compile the editor for the three targets as usual (Android
check included, as for any editor change) and add no platform seam: the channel and crypto are
`std::net` and `snow`, both portable.

## 16. Full exclusion list for v0.8

Internet transport, relays, NAT traversal, discovery, accounts; automatic host promotion or
migration; OT/CRDT merge of concurrent edits; multi-entity-type optimistic local apply; graph
documents (spec 67 § 10); concurrent same-entity editing; cooked-output or cook-cache replication;
per-machine divergent preview negotiation; presence-datagram encryption; voice, chat or comments
(review notes stay the saved-with-level markers of `specs/19`); session recording beyond the opt-in
export; per-asset secrecy between participants; extension installs, builds, filesystem operations
outside asset roots, and arbitrary agent methods outside scope-and-permission dispatch.

## 17. Plan

Five lanes, ordered; every change writes its failing tests first, ships its book/COVERAGE additions,
its provenance rows and its release fragment, and runs the cross-cutting coverage tests if it adds a
method, format page or fuzz target. Briefs are `queue/staged/v08/818N-<lane>.job` (8185-8189).

| Id | Lane | Builds | After | Acceptance in one line |
|---|---|---|---|---|
| 8185 | `v08-coedit-stream-core` | § 3, § 4, § 6.1-6.7: session channel, frames, request envelope, host pipeline, commit broadcast, session log, replay buffer, resync, loopback harness; the `editor.collab_participants` response gains `edit_channel`, `epoch`, `sequence`, `syncing` | this spec merged | two loopback worlds converge on interleaved commits (digest equality); dedup returns the recorded result twice; a forced seq gap replays from the buffer and an older one rebuilds from a snapshot with undo cleared; a 257-target request is `collab_too_many_targets`; no test reads a clock |
| 8186 | `v08-coedit-locks-conflicts` | § 7, § 10 lock UI, § 6.4 gesture coalescing | 8185 | two authors on one entity: the second gets `collab_locked` naming holder and entity, atomically (nothing of a multi-entity request applies); stale `base` is `collab_stale_revision` with current revisions; undo of an untouched commit succeeds and of an intervening one refuses `collab_undo_conflict`; lease expiry at stepped TTL frees the entity; host loss keeps converged worlds |
| 8187 | `v08-coedit-crypto-access` | § 5, § 8: Noise edit channel over `regia_net::crypto`, host key + pinning, counters/replay/rekey, scopes, remote dispatch through permissions and audit, `host.key`/pins formats, the `collab_participants` `host_fingerprint`/`pin_state` fields | 8185 | a plaintext frame is refused; a replayed counter is dropped; a changed host key on a pinned address is `collab_host_key_changed`; a scope-less method is `collab_scope` and a permission-denied method keeps its dispatcher code; every remote call appears in the audit log as `coedit/<id>/<name>`; `cargo deny check` unchanged (no new external dependency) |
| 8188 | `v08-coedit-asset-repl` | § 9: manifest, chunked pull/push, claims, atomic rename, live-cooker hand-off, provenance, bounds, § 9.6 codes | 8185 and 8187 | a pushed asset arrives byte-identical (BLAKE3 verified) and the host's live cooker imports it from the primary root; a corrupted chunk discards and retries once then `collab_asset_corrupt`; a claim blocks a second push; a 2 GiB+1 file is `collab_asset_too_large`; a write outside the root is `collab_asset_out_of_root`; the manifest is bounded |
| 8189 | `v08-coedit-agent-soak` | § 12 remaining methods (the `collab_participants` response gains `manifest_counter` after 8188; `edit_channel`, `epoch`, `sequence` and `syncing` landed with 8185; `host_fingerprint` and `pin_state` with 8187), § 10 panels, § 13 fuzz target, § 14 budgets and spans, coverage consolidation, the real-LAN measurement round | 8186, 8187 and 8188 | the loopback soak (8 participants, mixed edits and assets, seeded) runs clean with counters only; the LAN round records the § 14 table in `docs/perf-log.md`; `book_cli_coverage`, `fuzz_targets` and `check-formats` are green; every § 12 method and code is on the book page and in COVERAGE |

Critical path: 8185 → 8186 and 8187 (parallel) → 8188 (after 8187) → 8189. About 24 work hours
total; the maintainers' decision-4 answer gates the whole item (the plan's default parks it, so the briefs
release only on that answer, and nothing here starts otherwise).

## 18. Corrections to existing specs

The build changes append these (this spec's lane changes no shared text but `docs/decisions.md` and the
specs README row):

- `specs/19` § 10.16 names ADR-7752 as the edit-replication design for the later wave; the
  "LAN collaboration presence" section's closing contract paragraph gains one appended sentence
  pointing at this spec and ADR-10314 as that wave's design (8185).
- `specs/23` § 5 Sandbox's "Narrow exception (ADR-7842)" bullet gains one appended sentence: a second
  narrow exception (ADR-10314) covers the accepted-session edit channel — one Noise-encrypted TCP
  socket per participant on an explicitly supplied numeric LAN address, carrying only requests,
  commits, leases and asset chunks through host dispatch, never exposing the agent listener
  (8187).
- `docs/03-workspace-and-dependencies.md` documents the existing `regia_editor` → `regia_net` edge
  (already present for the Net panel, `pie_net`) with its crypto-reuse row when 8187 lands; no new
  external dependency.

## 19. Provenance (for the build changes' `docs/provenance.md` rows)

| Algorithm | Public source | Lane |
|---|---|---|
| Noise protocol suite, `NX` pattern, rekey, PSK-free handshake | Noise Protocol Framework revision 34 specification (noiseprotocol.org; already ADR-1901 for the net stack) | 8187 |
| Per-record counter with sliding replay window | RFC 6347 § 4.1.2.6 (DTLS 1.2 epoch/sequence window), public IETF text | 8187 |
| Leases with time-to-live for distributed mutual exclusion | Gray & Cheriton, "Leases: An Efficient Fault-Tolerant Mechanism for Distributed File Cache Consistency", ACM TOCS 7(3), 1989 | 8186 |
| Deadlock-free all-or-nothing acquisition by ordered keys | Two-phase locking with a fixed lock order; Gray, "Notes on Data Base Operating Systems", 1978, § 5.F | 8186 |
| Why host serialization instead of transformation/merge | Ellis & Gibbs, "Concurrency control in groupware systems", SIGMOD 1989; Shapiro et al., "Conflict-free replicated data types", SSS 2011 (both cited as the rejected alternatives; the design is original Regia composition) | 8185 |
| Content-addressed chunked transfer with hash verification | Aumasson et al., BLAKE3 public documentation and paper (public); chunk manifest and retry are original code | 8188 |
| Atomic file publication (tmp + rename) | Existing Regia save discipline (`specs/12` save rules); no outside source | 8188 |
| Idempotent request dedup by client id with recorded result | Original design following the request/response discipline of JSON-RPC 2.0 id semantics (public spec) | 8185 |

## 20. Questions for owner

1. **Decision 4 (the gating answer).** Is live co-editing beyond LAN presence (P-333) in v0.8's
   "complete"? The plan's default parks it; these five briefs release only on the answer. If parked,
   this spec waits whole (nothing decays: it names no shipped default-on behavior).
2. **Presence datagram encryption.** § 8.1 leaves the presence wave's datagrams unencrypted (names,
   cameras, selections on the LAN). Fold them into the encrypted channel, or leave as built?
   Recommendation: leave (replaceability).
3. **Session-log retention.** The export (§ 11) is opt-in, off by default, hashes only. Should a
   session also export on session end automatically for review workflows, and if so for how long?
4. **Scope defaults.** Acceptance offers `observe` by default and the host raises it by hand (§ 5.1).
   Should `edit` be the default for single-team studios instead? Recommendation: keep `observe`.
5. **Asset caps.** 2 GiB per file, 64 MiB in flight, 65,536 manifest rows (§ 9.4). Fine for the
   project's asset sizes? The numbers are in one table and move in one place.

## 21. Session archive and restore (P-336)

The 12-02 O-PARITY ruling includes this workflow in v1, including NICE rows.
This section supersedes § 16's exclusion of recording beyond the log export
for archive/restore only. Implementation follows the full § 17 chain: presence
alone cannot produce an edit-session archive. At the 0330bce2cf base only presence
is built, so this section is a contract, not a claim of a shipped restore method.

An archive is an explicit host action at a committed sequence boundary, after
in-flight requests and asset transfers drain. It captures an ordinary converged
level snapshot and source-asset manifest, the bounded committed log through that
sequence, engine/protocol/schema versions and content hashes. It excludes tokens,
private host keys, pins, sockets, pending requests, cached responses, leases,
claims and participant admission state. Asset bytes are opt-in; otherwise every
referenced source must already exist with the recorded hash at restore time.
The archive names its source epoch and sequence for review, never for resuming
network identity. No credentials or absolute machine paths enter the archive.

`editor.collab_archive { path, include_assets: false }` (host, assets permission)
requires a project-relative destination beneath `.regia/collab/archives/` and
publishes a new directory by temporary-directory rename. It never overwrites an
archive. A versioned manifest is written last inside staging; it records relative
paths, byte counts and BLAKE3 digests. Bounds: 65,536 files, 2 GiB per file, 8 GiB
in total and 4,096 log entries. Reject traversal, symlinks, duplicate or
case-colliding paths, unknown versions and resource-limit violations before
publication. Cancellation removes only its own staging directory.

`editor.collab_restore { path, confirm: false }` (local host, edit_scene plus
assets permission) first validates the entire manifest, hashes, source availability,
engine/schema compatibility and all bounds without changing the current world.
The default returns a preview (epoch/sequence, entity and asset counts, missing
sources, incompatibilities). `confirm: true` requires no active session and no
unsaved local document. Restore constructs a replacement world in staging and
publishes only after every dependency and ordinary level load succeeds. Failure
leaves the current world and project files intact. Success clears undo and opens
the converged level offline, retaining the archive as immutable evidence. Hosting
again creates a fresh epoch and token, empty leases/claims/dedup and fresh explicit
participant admission; it does not replay archived commands into a live world.

Errors: `collab_archive_not_host`, `collab_archive_busy`,
`collab_archive_bad_path`, `collab_archive_exists`, `collab_archive_limit`,
`collab_archive_io`, `collab_restore_active_session`, `collab_restore_dirty`,
`collab_restore_version`, `collab_restore_schema`, `collab_restore_corrupt`,
`collab_restore_missing_asset`. No method is registered until implemented.
The build adds its versioned format page, migrator/upgrade-project registration,
agent guide and per-method coverage together, never a frozen level or `.meta`
shape change.

Acceptance after the co-editing chain: archive two converged worlds after mixed
edits and asset commits; restore offline and compare entity/component and asset
digests; start a new session and prove no participant, lease or credential carries
over. Tampered hashes, missing external assets, unsupported versions, symlinks,
traversal, case collisions, active-session and dirty-document restore all refuse
without mutation. Inject IO failure at each publication boundary and cancellation
during staging; no partial archive or project write becomes visible. Drive the
whole workflow through the new agent methods with fixed-step loopback transport.
