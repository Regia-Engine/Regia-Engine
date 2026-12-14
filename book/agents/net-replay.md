# Network replay (agents)

Record what a server sends, to a file or to a memory ring, and play it back with no server (`regia_net::recorder`,
`regia_framework::net_replay`, spec 103, ADR-3021). Guide topic `net-replay`. Not the local replay system: [demo recording](demo.md) stores input
and simulates again; this stores the replicated stream and applies it.

## Recording

`net.replay_record_start` adds a virtual connection on the server. It is a non-owner, so `OwnerOnly` components and owner-addressed messages are
not recorded. It has no budget: every change goes in on every send tick. Real clients receive the same bytes with it and without it,
and `net.peers` does not list it.

```json
{ "method": "net.replay_record_start", "params": { "path": "match.netdemo", "keyframe_s": 5, "max_bytes": 1073741824 } }
{ "method": "net.replay_record_stop" }
```

- The file appears at `path` only when it closes. A size or time cap ends it cleanly inside the cap: `net.replay_state` shows `ended` and `net.replay_record_stop` collects it. A level change ends it too (one file holds one level).
- A size cap, a time cap or a slow disk closes the file on the writer thread, so the server's tick never waits for the disk; `net.replay_record_stop` waits for that close and reports how it went. A world dropped with a file still recording closes it the same way, so a clean exit keeps the recording. A crash leaves `<path>.<pid>.<n>.tmp`, with what reached the disk.
- A file that appeared at `path` during the recording is not replaced unless `overwrite` is on, and a rename that fails does not delete the recording: both errors name the tmp path where the whole file stays.
- `level` is a label for the header. What ends a recording is the session's level moving, whatever the label says.
- Paths follow the [agent path rules](safety.md): relative to the project, or under the project, the temp directory or an `output_roots` entry.
- `view`: `everything` (default, skips relevance) or `player:<peer>`: the set that peer holds at each tick, with its hysteresis and linger. If the peer leaves, the set freezes (`view_peer_gone`).

### Instant replays and kill-cams

A ring keeps the last seconds in a fixed block of memory, and an export writes them out while it keeps running:

```json
{ "method": "net.replay_record_start", "params": { "ring_seconds": 30, "ring_bytes": 16777216 } }
{ "method": "net.replay_ring_export", "params": { "path": "killcam.netdemo", "seconds": 10 } }
```

The export starts at the newest keyframe at or before that point, so it can hold up to `keyframe_s` more. A file and a ring can run together on one connection, with one view; the connection makes keyframes at the shorter interval, the ring keeps those at least its own `keyframe_s` apart, so a file's interval does not shorten the ring's history. A session that travels starts the ring over, so an export holds one level. `ring_bytes` is at most 4 GiB, allocated whole at the start. A segment larger than the ring empties it and counts `overflows`; the ring recovers at the next keyframe.

## Playback

`net.replay_open` plays a file in a world with no running session, with the same components and messages registered in the same order. No server runs. Frames go through the normal client path, so copies spawn from prefabs, proxies interpolate, despawns wait for their tick and message handlers run.

```json
{ "method": "net.replay_open", "params": { "path": "match.netdemo" } }
{ "method": "net.replay_seek", "params": { "fraction": 0.5 } }
{ "method": "net.replay_play", "params": { "speed": 2.0, "follow": 12 } }
{ "method": "net.replay_state" }
```

- **Seek** goes to the nearest keyframe and applies deltas forward. It is silent: state only, no messages. It lands on the next frame (a very long segment takes a few); wait for `seeking: false`. `generation` counts seeks.
- **Speed and pause** move the interpolation clock too: a pause freezes proxies without starving them. At the last tick the player pauses with `ended: true`; `playing: true` starts over from the first tick, with its messages. `net.replay_close` ends the replay: the copies go and the world's network mode comes back. A session started while a replay is open takes over: the player stops with `netdemo_session_active` and leaves the session's entities and traffic alone.
- **Camera:** `follow` is a `NetId`, and it survives seeks and the copy's despawn. `null` is a free camera. Both drive `SpectatorCamera`: add `SpectatorPlugin` and a `SpectatorView` camera. A game with its own camera reads `follow_entity`.
- **`resync_unanswered`** counts copies the client path asked the absent server to send again. A recording answers these in advance for references it can see (a target that spawned or despawned), so a small count is normal; `net.pending_refs` shows what is still waiting.

### What differs from linear play after a seek

A keyframe is what a client joining at that tick receives. A `SpawnOnly` or `SpawnThenOwner` component that changed after its spawn shows the new value after a seek and keeps the old one in linear play, and a component whose predicate audience stopped matching is absent after a seek. Likewise a level-bound copy that was out of scope seeks to its level state.

A level-bound entity the recording removed cannot come back from a keyframe: host code that reloads the level passes `ReplayOptions::level_restore` to `regia_framework::net_replay::open_replay`. Without it such a copy spawns bare and logs `net.level_entity_missing`.

### The local player and the scrub bar

`local_player` (on `net.replay_open` or `net.replay_play`) plays one copy, by `NetId`, as the local player (spec 103 § 15, ADR-11213). Between
recorded snapshots the player runs the world's predicted schedule (`regia_net::predict`) on that copy once per tick, so it moves on the playhead's
tick instead of waiting for the next snapshot, as the recorded player's own client showed it. At each snapshot the prediction for that tick is
checked against the recorded values with the registered tolerances: `prediction.matched` or `prediction.corrections` counts it, and the copy takes
the recorded values. Every other copy stays a proxy.

```json
{ "method": "net.replay_play", "params": { "local_player": 12, "scrub_bar": true } }
{ "method": "net.replay_state" }
```

- A recording holds no input (its connection owns nothing), so predicted systems read whatever `InputCommand` the world holds. Motion that follows from
  replicated state (a speed, a path, a mover) predicts exactly; a change of input shows as one correction at the next snapshot. `max_error_m` is the
  largest correction.
- The copy carries `NetOwnedLocally` while it is the local player, so interpolation leaves it to the prediction. Its `NetRole` stays `Proxy` outside
  the predicted run, so the live prediction pipeline never sees it. `local_player: null` makes it a proxy again.
- A seek, a restart and a different copy start the prediction over at the next snapshot. `predicted_tick` is the tick the copy is at; `snapshot_tick`
  is the newest recorded snapshot applied to it. A fast play predicts several ticks per step and re-runs from each snapshot that applies after it
  (`prediction.resimulated`).

`scrub_bar: true` shows the replay scrub bar (`regia_framework::net_replay_scrub::NetReplayScrubPlugin`, with `NetReplayPlugin` and the runtime UI):
a play/pause button, a slider over the recording's ticks with a mark at every keyframe, a Seek button and a label. Moving the slider chooses a
tick and moves nothing; committing seeks there once:

| Input | Does |
|---|---|
| Pointer | Releasing the slider (a click or the end of a drag) seeks to the chosen tick |
| Tab / Shift+Tab | Moves the focus through the play button, the slider and the Seek button |
| Arrow keys on the slider | Choose one tick back or forward |
| Page Up / Page Down on the slider | Choose one second back or forward |
| Home / End on the slider | Choose the first or the last tick |
| Enter on the slider, or on the Seek button | Seeks to the chosen tick |
| Enter on the play button | Runs or pauses |

`net.replay_state` gives `player.scrub_bar: { open, chosen_tick, seeks }`, or `null` in an app without the bar. An agent can also drive the bar through
the UI methods (`ui.type` with `Tab` and `Enter`).

## Methods

| Method | Mode | Params | Returns |
|---|---|---|---|
| `net.replay_record_start` | play (server; client with `view: "own"`) | `{ path?, ring_seconds?, ring_bytes?, view?, keyframe_s?, max_bytes?, max_seconds?, level?, overwrite?, set? }` | the recorder's state, as `net.replay_state`'s `recorder` |
| `net.replay_record_stop` | play (server; client recording its own stream) | `{ target? }`: `file`, `ring` or `both` | `{ file?: { path, bytes, ticks, keyframes, first_tick, last_tick, reason }, ring? }` (a demo set: `path` is the manifest, the counts are its segments' sums) |
| `net.replay_ring_export` | play (server) | `{ path, seconds?, overwrite? }` | `{ path, bytes, ticks, keyframes, first_tick, last_tick, reason }` |
| `net.replay_open` | play | `{ path, paused?, interpolate?, local_player? }` | `{ header: { protocol_hash, level, engine_version, view, send_every_ticks, keyframe_every_ticks, components, messages }, player }` |
| `net.replay_seek` | play | exactly one of `{ tick }`, `{ seconds }`, `{ fraction }` | the player's state |
| `net.replay_play` | play | `{ playing?, speed?, follow?, local_player?, scrub_bar? }` | the player's state |
| `net.replay_close` | play | none | `{ closed }` |
| `net.replay_state` | read | none | `{ recorder: { running, view, view_peer_gone, file?, ring?, keyframes_skipped, ticks_skipped, scratch_grows, ticks }, player: null \| { tick, first_tick, last_tick, tick_hz, seconds, total_seconds, playing, ended, seeking, speed, generation, camera, follow_entity, keyframes, resync_unanswered, error, level, segment, segments, local_player, local_entity, predicted_tick, snapshot_tick, prediction: { ticks, resimulated, checked, matched, corrections, max_error_m, last_checked_tick }, scrub_bar: null \| { open, chosen_tick, seeks } } }` |

`scratch_grows` counts how often a working buffer of the tick path grew (the chunk buffers and the compression buffer): flat after warm-up. Files are `.netdemo` version 2: a keyframe or tick chunk of 64 bytes or more is stored lz4-compressed when that is smaller, and playback reads it decompressed (SP-43, ADR-10748). Version 1 recordings still play; `regia upgrade-project --write` stamps them version 2 without touching their frames. `keyframes_skipped` counts keyframes over the 64 MiB chunk limit; a seek falls back to the one before. `ticks_skipped` counts ticks over that limit: a keyframe follows at once and playback jumps to it. `file` holds `ended` once a cap, a slow disk or a level change ended it, and `error` once a write failed.

## Errors

`F0002` with `data.reason`.

| Code | When | Do |
|---|---|---|
| `net_not_running` | The app has no net runtime | Add `NetPlugin` |
| `net_not_server` | Recording on a client with a view other than `own`, or a ring on a client | Record on the server's world, or use `view: "own"` |
| `recorder_busy` | That kind already runs, or a recording that ended by itself waits to be collected | `net.replay_record_stop` |
| `recorder_idle` | No file recording runs | `net.replay_record_start` |
| `recorder_view_conflict` | The file and the ring share a connection and a view | Use the running view, or stop it |
| `recorder_view_invalid` | `view` is not `everything` or `player:<peer>` with a connected peer | `net.peers` lists them |
| `recorder_config_invalid` | A setting is out of range; the message names it | See Methods |
| `ring_idle` | No ring runs | `net.replay_record_start { ring_seconds }` |
| `ring_empty` | The ring holds no whole segment yet | Export after its first send tick |
| `netdemo_exists` | A file is at the path and `overwrite` is off. At a stop: it appeared during the recording, and the message names the tmp path that holds the recording | Another path, or `overwrite: true` |
| `netdemo_io` | A file operation failed; nothing appeared at the path. If only the rename failed, the message names the tmp path that holds the recording | Check the path and the disk |
| `path_outside_project` | `path` is absolute, has `..` or leaves the allowed roots (`data.path_reason`) | See [safety](safety.md) |
| `netdemo_not_a_demo` | The file is not a `.netdemo` | Open a recording |
| `netdemo_version` | Its `format_version` is not one this build reads | `docs/formats/netdemo.md` |
| `netdemo_protocol_mismatch` | It belongs to another protocol; the message names the first differing row | Play it with the build that recorded it |
| `netdemo_truncated` | The file ends early | It was cut after it closed: record again |
| `netdemo_corrupt` | A checksum, a length or a frame is wrong (at open, or as `error` in `net.replay_state` mid-play) | Record again |
| `netdemo_session_active` | This world hosts, joined or records a session, or one started while a replay was open | Leave it first, or open the replay in a client world |
| `replay_closed` | No replay is open | `net.replay_open` |
| `replay_seek_range` | The target is outside the recording | `net.replay_state` gives the range |
| `replay_already_open` | A `NetReplayPlayer` of this world is open: a second `NetReplayPlayer::open` is refused (ADR-8762). `net.replay_open` replaces the running replay instead | Close the open player first |
| `replay_scrub_bar_missing` | `scrub_bar` was given in an app without the replay scrub bar; nothing changed | Add `NetReplayScrubPlugin` (with `NetReplayPlugin` and the runtime UI) |

## Own-stream recordings and cross-level demos (frozen formats, ADR-10868)

Two shapes are frozen in format batch 3 (spec 103 § 15); v0.9 records and plays both (ADR-11212).

- **Own view.** A `.netdemo` version 2 header may carry view kind `2`, an own stream: what one client was delivered,
  its owner-only values and the messages addressed to it included. `net.replay_open` reports its `view` as
  `own:<peer>`. Its frames are stored in delivery order, so a frame's tick may be older than its chunk's (never
  newer). The server recorder refuses an own view (`recorder_view_invalid`).
- **Recording your own stream.** On a client world, `net.replay_record_start { path, view: "own" }` (Rust:
  `start_recording` with `RecorderView::Own(<this client's peer>)`) records every frame the client is delivered,
  before the client path reads it. Start it before the client joins: the join frame is the file's keyframe, so a
  client that has already applied a frame gets `recorder_config_invalid`. Lines the client sends come into its file
  as the server returns them (a chat relay, a command's result); what the client sends is not stored, because a
  `.netdemo` plays by feeding a client inbox. The stream wire only: a connection on the state channel ends the
  recording with `recorder_config_invalid`. No ring on a client (`net_not_server`). `net.replay_record_stop` closes it.
  Frames delivered before the join frame are held for the first chunk up to the chunk limit: past it, the recording
  fails at once and `net.replay_record_stop` returns `recorder_config_invalid`. A later tick chunk past the limit ends
  the file cleanly before that tick (`size_cap`).
- **Demo set.** A `<name>.netdemoset.ron` file lists the per-level `.netdemo` recordings of one session in play
  order (one `.netdemo` still holds one level). `net.replay_record_start { path: "demos/match.netdemoset.ron", set: true }`
  records one on a server: each level goes to `demos/match/001.netdemo`, `002.netdemo`, ...; session travel closes a
  segment with `level_changed` and opens the next from a keyframe; a cap or a slow disk ends the set; the caps apply
  per segment; `net.replay_record_stop` writes the manifest. Each segment's level is the session's (`level` names it
  only while no session names one; a set with no level name at all is `recorder_config_invalid`).
- **Playing a demo set.** `net.replay_open` with a `.netdemoset.ron` path checks every segment against its row (level,
  header checksum, first and last tick, `level_changed` on all but the last, one view kind, rising ticks) and plays
  them as one timeline: `first_tick` and `last_tick` span the set, `level` and `segment` follow the playhead, the
  world resets between segments and `ReplayOptions::level_restore` runs with the next level. A seek may cross
  segments; a tick between two segments (the travel's load) lands on the next one's first tick. A segment that does
  not match its row is `netdemo_set_invalid`. Codes of the set's loader `NetDemoSet::from_ron_str`:

| Code | When | Do |
|---|---|---|
| `netdemo_set_version` | `format_version` is missing or not 1; the message names the version | `docs/formats/netdemoset-ron.md` |
| `netdemo_set_parse` | The text is not RON of the set's shape, or holds a field the format does not define | Fix the named field |
| `netdemo_set_invalid` | A rule is broken (no segment, a path that leaves the folder or does not end in `.netdemo`, a file listed twice, an empty level, `first_tick` after `last_tick`, more than 4,096 segments, more than 1 MiB) | Fix the named segment |
| `netdemo_set_write` | Writing the canonical text failed (not produced by the methods: the recorder writes a set it built) | Report it |

## See also

[Net replication (agents)](net-replication.md), [Net interpolation (agents)](net-interpolation.md), [Demo recording](demo.md), the format [`.netdemo`](../../docs/formats/netdemo.md).

`regia upgrade-project` checks demo-set contents in dry-run and write modes before changing project
files (ADR-10903). A current valid set stays byte for byte, with no backup needed. An invalid set or
an unsupported version stops the command; newer demo sets receive the documented `no migrator`
diagnostic. A directory named `.netdemo` is allowed, but the final recording filename must have a
name before `.netdemo`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
net.replay_close
```
