# Net lockstep (agents)

<!-- index: Lockstep -->
<!-- index: Rollback -->
<!-- index: Desync -->
<!-- index: Host migration -->

`regia_net::lockstep` is the engine's lockstep mode (spec 120 § 7.1-7.5, ADR-8146 and ADR-8212): one host decides one frame
per tick, every seat sends its inputs stamped for a later tick and steps its simulation only from frames. This page is
what an agent reads to check a lockstep match: the `net.lockstep` method, what its numbers mean, and how to verify the
behaviors. The player-facing description is in [Networking](../user-guide/networking.md). The task
procedure is [Lockstep and rollback](../how-to/online/lockstep-and-rollback.md).

## `net.lockstep`

`net.lockstep {endpoint?}` reports every lockstep host and seat the game publishes into `NetAgentState` with
`regia_net::lockstep::net::publish_host(host, label, now_ms, state)` and `publish_seat(seat, label, state)`. Without
`endpoint` it lists all of them; without the bridge resource the list is empty.

```json
{ "endpoint": "host" }
→ { "endpoints": [{ "label": "host", "role": "host", "tick": 7204,
      "delay_ticks": 6, "delay_from": 1321, "delay_target_ticks": 6,
      "delay_raises": 2, "delay_lowers": 1, "calm_windows": 3, "gap_ticks": 7,
      "datagrams_sent": 28816, "datagram_bytes_sent": 801122, "stream_bytes_sent": 0,
      "checkpoints_agreed": 240, "last_agreed_tick": 7200,
      "desyncs": 0, "resyncs": 0, "host_resyncs": 0, "ties": 0, "fp_env_corrections": 0,
      "late_stamp_suspects": [],
      "seats": [{ "seat": 1, "frame_lag_ticks": 4, "frame_lag_max_ticks": 9,
                  "inputs_missing": 12, "inputs_late": 3, "inputs_too_far_ahead": 0,
                  "lateness_p99_us": 61200, "loss_run_p99": 2, "delay_need_ticks": 6,
                  "extra_lead_ticks": 0, "resyncs": 0, "self_heals": 0, "resyncing": false,
                  "stream_frames": 0, "hole_repairs": 1, "lagging": false,
                  "member": true, "silent_ms": 16, "interrupted": false, "catching_up": false,
                  "inputs_late_merged": 3, "inputs_held": 0,
                  "late_stamp_suspect": false, "late_stamp_flags": 0,
                  "input_hold_p10_us": 0, "input_margin_p50_us": 38800, "hold_released": false }],
      "match_end_tick": null, "seats_timed_out": 0, "seats_left": 0, "catchups": 0 }] }
```

Host fields:

| Field | Meaning |
|---|---|
| `tick` | The next tick the host builds. |
| `delay_ticks`, `delay_from` | The input delay in force and the first capture tick it applies to. Every seat's frames carry the same pair. |
| `delay_target_ticks` | What the measurements ask for: `ceil(input lateness p99 / tick) + loss delay` of the seat that needs the most (`DelayPolicy::Shared`) or the median seat (`PerSeat`), inside `min_delay_ticks..=max_delay_ticks`. `null` before the first samples. |
| `delay_raises`, `delay_lowers`, `calm_windows` | A raise is at once and to the target. A lower is one tick after `calm_windows_to_lower` (5) calm windows in a row; `calm_windows` is the count so far. |
| `gap_ticks` | Ticks no capture maps to (the start and each raise): listed empty for every seat, not counted as missing. |
| `datagrams_sent`, `datagram_bytes_sent`, `stream_bytes_sent` | Lockstep payload bytes (transport headers not included). Stream bytes are frames that did not fit a datagram, plus quorum orders. |
| `checkpoints_agreed`, `last_agreed_tick` | Checkpoints (every `hash_every` ticks) whose votes were equal, and the last tick with a reference hash. |
| `desyncs`, `resyncs`, `host_resyncs`, `ties` | Checkpoints whose votes differed; state transfers ordered (seats and host); transfers ordered for the host's own simulation; tallies without a strict majority. |
| `fp_env_corrections` | Times the stepping thread's float environment was not the IEEE default when a frame was handed out (it is put back each time). Not zero means foreign code changes it on the simulation thread. |
| `seats[].frame_lag_ticks` | Frames built that the seat has not acknowledged: about a round trip in ticks. Rising without bound means the seat stopped acknowledging. |
| `seats[].inputs_missing`, `inputs_late`, `inputs_too_far_ahead` | Ticks built without the seat's input (gap ticks excluded); inputs whose first copy arrived after their frame; inputs refused for being at or past the host's input buffer. |
| `seats[].lateness_p99_us`, `loss_run_p99`, `delay_need_ticks` | The seat's input lateness p99 over the last window; the loss delay of its link in ticks (the larger direction): the delay that all but 0.5 % of the direction's datagrams stay within, from how often the link loses and how long its runs are, never above the longest run of the last minute (0 on a link that loses under 0.5 %); and the delay the seat alone needs. |
| `seats[].extra_lead_ticks` | Ticks the seat stamps ahead of the frame delay (`DelayPolicy::PerSeat`, or a rollback seat lead with `LockstepConfig::rollback_seat_lead`); 0 otherwise. |
| `seats[].resyncs`, `self_heals`, `resyncing` | Counted state transfers; self-check repairs; the seat's votes are ignored until one matches the reference again. |
| `seats[].stream_frames`, `lagging` | Frames handed to the stream for the seat; the seat fell behind the frame log and needs a state transfer. |
| `desync_reports`, `last_desync` | Probe reports so far, and the newest: `{checkpoint, voter, reference, first_diverged_tick, last_agreed_tick, subsystem, subsystems}` (spec 120 § 7.6, ADR-8211). `subsystem` is the first diverged subsystem; `null` when the game hashes with `report_hash` only (no rows), when only the world hash differs, or when the rows were gone. |
| `seats[].hole_repairs` | Times the seat reported a frames datagram that started past the frames it had, and got every unacknowledged frame again. Under `FrameRedundancy::Interleaved` that is every loss run of two or more whose first datagram after it was a shallow one: the run is repaired by whichever arrives first, the next deeper datagram or the answer to the report. |
| `late_stamp_suspects`, `seats[].late_stamp_suspect`, `late_stamp_flags` | The seats whose inputs are held back right now (below); per seat the flag and how many times it was raised. |
| `seats[].input_hold_p10_us` | The hold nine in ten of the seat's inputs reached over the last ten seconds: from the datagram that first acknowledged the frame that opened the capture to the input's first arrival, plus the time its acknowledgements trail the transport's round trip when the game feeds that in (`note_transport_rtt`). `0` for an honest seat on any link; `null` under 240 samples. |
| `seats[].input_margin_p50_us` | The seat's median margin over the same window: how long before its frame was built an input arrived. |
| `seats[].hold_released` | Rollback only: the seat's median input over the last two seconds arrived more than the window after its frame was due, so the host builds due frames without holding them for it (its late inputs are merged late); it is held for again once its median margin is two ticks inside the window (ADR-8855). Always `false` in strict mode. |
| `seats[].member` | The seat is listed in the frames. A seat that is catching up to join is not, until its join frame. |
| `seats[].silent_ms`, `interrupted` | Milliseconds since anything of the seat arrived (since its admission when never heard); `interrupted` after `timeout.interrupt_ms` (1.5 s) of it, until it is heard again. |
| `seats[].catching_up` | The seat took a catch-up and has not reported the live edge yet. |
| `seats[].inputs_late_merged`, `inputs_held` | Late inputs merged into a later frame (so not lost); ticks the missing-input policy supplied the seat's input (`SeatInput::Held`). |
| `match_end_tick` | The last frame of the match (`end_match`), `null` while it runs. |
| `seats_timed_out`, `seats_left`, `catchups` | Seats removed for silence past `timeout.timeout_ms`; seats that left on request; catch-ups sent. |

A seat reports `role: "seat"`, `tick` (the next tick it steps), `delay_ticks`, `delay_from`, `gap_ticks`, its own
`datagrams_sent` and bytes, `fp_env_corrections`, and what redundancy did for it:

| Field | Meaning |
|---|---|
| `datagrams_lost` | Frames datagrams its sequence shows missing. |
| `frames_repaired`, `repair_ticks_max` | Frames it got from a later datagram, and the longest such repair in ticks. |
| `member`, `catching_up`, `catchups`, `match_end_tick` | Whether the seat is listed in the frames, is still stepping a catch-up, how many catch-ups it took, and the last frame of the match. |
| `single_losses`, `single_loss_repair_ticks_max` | Times exactly one datagram was missing while the seat had every frame before it, and the worst stall that cost, in ticks. It is 1 on a healthy match: the next datagram carries the lost frame. A loss the next datagram did not repair is counted when its frame arrives, with the whole stall. |
| `frame_bytes`, `frame_budget_bytes`, `frame_budget_refusals` | Bytes the seat's frames hold (the frames waiting to step and the stepped frames it keeps for catch-ups), the budget they may not pass, and frames payloads refused for passing it (below). |

### Frame budget

Frames are delta-coded: one bit says a seat sent the same input as the tick before, so a few hundred bytes on the wire
can stand for megabytes of inputs. A seat caps the bytes its frames hold (ADR-16198). Before it decodes each frame of a
payload it adds the frame's worst case to the bytes held; past `LockstepConfig::frame_budget_bytes()` it refuses the
whole payload with `lockstep_frame_budget` (a malformation, like a payload that does not decode) and applies none of
it. Each frame counts 16 bytes per listed seat, membership change and control record, plus the input and control
bytes it holds.

The budget is `frame_budget_seats × (max_input_bytes + 16) × (2 × frame_log_ticks + 512)` bytes. The defaults, 64
seats, 1,024-byte inputs and a 600-tick log, give 113,950,720 bytes (108.7 MiB). An honest match at those limits
holds at most 1,455 frames (600 stepped frames kept and 855 waiting), 96.8 MB; the other 257 frames' worth is room
for the worst case a frame is checked against before it decodes. `LockstepServerSettings::lockstep_config` raises
`frame_budget_seats` to the server's `max_seats`. A game that lists more seats than 64 sets it to its seat count.

```text
expect net.lockstep {"endpoint":"seat0"}: endpoints[0].frame_budget_refusals == 0
```

A rising `frame_budget_refusals` with an honest host means the seat's config is smaller than the match: raise
`frame_budget_seats` or `max_input_bytes` to the match's. Tests: `cargo test -p regia_net --lib
lockstep::tests::frame_budget` (`a_repeat_bit_flood_materializes_no_more_than_the_budget`,
`a_payload_past_the_frame_budget_is_refused_whole`, `the_honest_maximum_fits_the_default_frame_budget`).

## Late stamping

An honest seat samples the input of a capture tick when it steps the frame before it and sends it in the datagram
that first acknowledges that frame, so at the host the input's first arrival and that acknowledgement are the same
datagram: a hold of zero, on any link (latency, jitter and asymmetry cancel, and after a loss the next datagram
carries both). A modified client can sample later, as late as the input delay allows, and react to newer state than
everyone else. The host flags a seat (`seats[].late_stamp_suspect`, `late_stamp_suspects`, `HostEvent::LateStamp`)
when, over the last ten seconds and at least 240 inputs, nine in ten of its inputs were held two ticks or more and
its median margin before the deadline is no larger than that hold. The flag clears when the window no longer shows
it. **Nobody is kicked for it**: it is for the game and its operators to act on.

What is not flagged: a seat on a slow or lossy link (a small margin, no hold), and an application that samples one
frame after it stepped (a hold of a tick). What the host cannot see: a client that delays every packet it sends, the
transport's acknowledgements included, is a slow uplink to every measurement; what it gains is bounded by the input
delay minus its real round trip, and it is then the seat with the largest `delay_need_ticks`.

## Host migration

When the host quits, the match continues on the best connected seat (spec 120 § 10.5, ADR-8809;
`regia_net::lockstep::HostMigration`). Each seat has one `HostMigration` next to its `LockstepSeat`. The host shares a
`MigrationRoster` with `LockstepHost::share_roster`: each seat's Noise static key and address, the agreed re-host port, and
a per-match migration secret. It goes over the sealed link. A round-trip matrix follows every 3 s and whenever the seats
change. The game feeds the matrix with `note_transport_rtt` and, optionally, `note_pair_rtt`.

The election runs like this:

1. A seat has not heard the host for `migrate_after_ms` (3,000). Silence counts lockstep payloads and, with
   `LockstepSeat::note_host_heard`, the transport's keepalives.
2. Every seat ranks the survivors the same way: the lowest sum of round trips to the other survivors, ties by the
   lowest seat id. Seats that were silent at the host rank last.
3. The winner listens on the agreed port or one of the next 15 (`MigrationAction::Listen`).
4. The others connect with the winner's static key pinned (`MigrationAction::Connect`) and claim their place. They
   send the frames the winner lacks, then their next tick.
5. The winner waits for every survivor or `hello_wait_ms` (15,000). It then resumes at the highest next tick
   (`MigrationEvent::Promoted`, `take_host`).
6. A winner that does not answer within `next_candidate_after_ms` (3,000) is passed over for the next ranked seat.

Every message carries the match id, the migration epoch and the sender's seat. A keyed BLAKE3 MAC under the migration
secret authenticates it. Resume tokens are keyed by the same secret, so a seat, the old host included, can come back
to the re-hosted match with `LockstepHost::resume` and `catch_up`.

`HostMigration::annotate(&mut status)` adds a `migration` object to `net.lockstep`:

```json
"migration": { "phase": "following", "epoch": 0, "current_host": 0, "candidate": 2,
               "ranking": [2, 1, 3], "migrations": 0, "last_resume_tick": null,
               "refused": 0, "last_refusal": null, "matrix_version": 41, "roster": true }
```

| Field | Meaning |
|---|---|
| `phase` | `watching` (the host is live), `following` (electing, connected or connecting to `candidate`), `leading` (this seat won and waits for hellos). |
| `epoch` | Migrations this seat has been through. Messages of another epoch are refused. |
| `current_host`, `candidate` | The seat whose process hosts (`null`: a dedicated host), and the seat this one follows or is while electing. |
| `ranking` | The running election's order, best connected first. |
| `migrations`, `last_resume_tick` | Completed migrations, and the tick the last one resumed at (the highest next tick of the survivors). |
| `refused`, `last_refusal` | Migration messages refused, and the last refusal's code (below). |
| `matrix_version`, `roster` | The newest round-trip matrix this seat holds, and whether a roster arrived (no roster: no migration). |

Readout for the game: `MigrationEvent::HostLost`, `Electing { winner, rank }`, `Resuming { tick, in_ticks }`. The
countdown is `resume_lead_ms`, 1,000 ms by default. There is no minimum seat count (ADR-16110): a lone survivor wins
and resumes the match on its own, after `hello_wait_ms` when it expected others and none said hello. `NoCandidate` means
this seat is not one the matrix and roster list, so it can neither lead nor follow. On the resumed host, a seat that
said no hello stays in `seats[]` as a silent, lagging member until the timeout policy removes it (start grace, then
`timeout_ms`).

How to verify (the tests are in `crates/regia_net/src/lockstep/migration_tests.rs`, seeded virtual time):

- `the_host_drops_at_several_ticks_with_3_and_8_peers_and_the_match_continues`: the best connected seat hosts. Every
  survivor resumes at the highest next tick and keeps stepping, and all simulation hashes stay equal.
- `the_winner_dies_too_and_the_next_ranked_takes_over_after_3_s`.
- `peers_at_unequal_ticks_resume_at_the_highest_and_catch_ups_pass_the_stream_cap`: the winner lacks 360 frames
  (hello parts) and another seat lacks 450 (stream batches).
- `the_agreed_port_is_taken_and_the_winner_listens_on_the_next_one`, and
  `an_impostor_on_the_next_port_is_skipped_by_the_pinned_key`.
- `the_old_host_rejoins_the_migrated_match_as_a_player`, `the_migration_completes_under_reorder_and_loss`,
  `two_migrations_in_a_row`, `a_non_member_can_neither_win_nor_join_the_election`.
- `the_host_of_two_drops_and_the_lone_survivor_hosts_and_keeps_stepping` (and the variants where the other survivor or
  the ranked winner dies with the host): the last seat hosts, resumes at its next tick, steps its own inputs, and its
  state equals a solo replay of its input log. `an_election_over_one_remaining_seat_elects_that_seat`.
- `the_lone_survivor_of_two_resumes_without_a_listener_when_every_port_is_taken`,
  `a_winner_that_cannot_listen_resumes_alone_once_the_other_survivor_is_given_up`: a lone winner needs no listener.

## Error codes

| Code | When |
|---|---|
| `lockstep_unknown_endpoint` | `net.lockstep` named a label no host or seat published. |

`LockstepError::code()` gives the codes a game reports for refused lockstep payloads and calls:
`lockstep_malformed`, `lockstep_input_invalid`, `lockstep_input_too_large`, `lockstep_unknown_seat`,
`lockstep_not_started`, `lockstep_no_local_seat`, `lockstep_capture_closed`, `lockstep_catchup_gap` (a catch-up from a
state older than the frame log, or from a tick not built yet: take a newer state), `lockstep_resume_refused` (the token
names no seat that may come back: forged, the seat left, or past `resume_window_ms`), `lockstep_match_ended` (an input
after the last frame), `lockstep_frame_budget` (a frames payload that would make the seat's frames hold more than
its frame budget; above). A match that ends on a tie it cannot decide ends with `desync_unresolved`. `HostEvent::SeatRemoved`
carries the reason: `desync` (after `max_resyncs`), `timeout` (silent past `timeout.timeout_ms`, or past the start
grace for a seat never heard), `left` (the seat asked). A game whose host simulation is outvoted past `max_resyncs`
(`HostEvent::HostFault`) ends the match with `host_desync` until host migration lands
(`regia_net::desync::{DESYNC, HOST_DESYNC, DESYNC_UNRESOLVED}`).

`MigrationError::code()` gives the codes of refused migration messages (`migration.last_refusal`):
`migration_malformed` (does not decode), `migration_no_roster` (the host never shared a roster), `migration_bad_mac`
(another match, or a MAC that does not verify under the migration secret: a process outside the match),
`migration_not_member` (the sender is no seat of the roster or the election), `migration_stale_epoch` (a message of
another migration), and `migration_unexpected` (it does not fit what the seat is doing, for example a hello to a seat
that does not lead).

## Checks

```text
wait_until net.lockstep: endpoints[0].tick > 600
expect net.lockstep {"endpoint":"host"}: endpoints[0].desyncs == 0, endpoints[0].resyncs == 0
expect net.lockstep {"endpoint":"host"}: endpoints[0].delay_ticks <= 15
expect net.lockstep {"endpoint":"seat1"}: endpoints[0].single_loss_repair_ticks_max <= 2
expect net.lockstep {"endpoint":"host"}: endpoints[0].late_stamp_suspects == []
```

- **A lost datagram does not stall.** Put loss on the host with `net.conditioner_set {endpoint:"server", config:{loss:0.03}}`,
  run, and read each seat: `datagrams_lost` rises, `single_loss_repair_ticks_max` stays 1, `stream_frames` stays 0.
  A loss run of two or more is repaired by the first or the second datagram after it; when the first one is a
  shallow one the seat also reports a hole (`hole_repairs` on the host). A burst longer than the redundancy window
  shows as a larger `repair_ticks_max` on the seat (the burst plus a round trip); the window then grows to cover
  such bursts, up to 16 frames.
- **Late stamping.** `late_stamp_suspects` is empty and every `input_hold_p10_us` is `0` on honest clients, whatever
  the conditioner does to the link. A seat listed there holds its inputs back: read its `input_hold_p10_us` and
  `input_margin_p50_us`, and decide by hand.
- **Delay raise and lower.** Add latency (`config: {delay_ms: 60}`): `delay_raises` goes up at once and `delay_ticks`
  reaches the target. Remove it: `calm_windows` counts to 5, then `delay_ticks` drops by one, every 10 s. Every seat
  reports the same `delay_ticks` and `delay_from`.
- **Hash authority.** `desyncs` counts checkpoints with differing votes. A seat with `resyncs > 0` was outvoted;
  `host_resyncs > 0` means the host's own simulation was outvoted and resynced from a seat (no seat is removed for
  it); `ties > 0` means a tally had no strict majority (two seats without an observer). The game sees the verdict as
  `HostEvent::Desync` with the seat, the checkpoint, the last agreed checkpoint and, after the probe,
  `HostEvent::DesyncLocated` with the first diverged tick.
- **The probe names the subsystem.** In a test build of a game that hashes with `record_state`, flip one subsystem on
  one seat at a tick with the game's `DesyncInject` hook, then:
  `wait_until net.lockstep {"endpoint":"host"}: endpoints[0].desync_reports >= 1` and
  `expect net.lockstep {"endpoint":"host"}: endpoints[0].last_desync.subsystem == "economy", endpoints[0].last_desync.first_diverged_tick == 100, endpoints[0].last_desync.last_agreed_tick == 99`.
  The verdict comes at the next checkpoint (`desyncs` is 1 at tick 120 for an injection at 100), the seat's
  `resyncs` is 1, and `resyncing` returns to `false` once its vote matches again.
- **A forged hash never ends the match.** A seat whose votes are forged shows `resyncs` 1, then 2, then leaves the
  `seats` list (removed with `desync`); the other seats' `tick` keeps rising and `last_agreed_tick` keeps moving.

- **Sessions** (ADR-8212). A seat whose game froze shows `silent_ms` rising and `interrupted: true` after 1.5 s while
  the host's `tick` keeps rising at the tick rate (nothing waits for it); with `missing_input: "hold"` its
  `inputs_held` rises instead of `inputs_missing`. It is removed when `silent_ms` passes `timeout.timeout_ms`
  (`seats_timed_out` + 1), never earlier and never for loss. After a reconnect the seat reports `catching_up: true`,
  then `false` within seconds, with the same `seat` number; a new seat appears in `seats[]` with `member: false` until
  its join frame.

```text
expect net.lockstep {"endpoint":"host"}: endpoints[0].seats_timed_out == 0
wait_until net.lockstep {"endpoint":"seat2"}: endpoints[0].catching_up == false
```

## Tests and the soak

- `cargo test -p regia_net --lib lockstep`: the core on virtual-time links (redundancy, delay switches, host input,
  stream fallback, hostile bytes, the quorum rules). `lockstep::tests::sessions` holds the partner game session scenarios: a
  silent seat never blocks the frame, late inputs merged with no press lost or doubled, a clean leave and the match
  end on the same tick everywhere, a killed seat removed at the timeout while the match ticks on, 3 s and 8 s stalls
  kept and 12 s past a 10 s timeout ejected, a slow loader kept inside the grace, a reconnect after 15 s in step within
  5 s with the same seat id, a late join, and the catch-up gap and budget.
- `cargo test -p regia_net_soak --test lockstep`: a host on a real `NetServer` and seats on real `NetClient`s over the
  soak kit's impaired network: 4 seats on `bad-wifi` for 5 minutes, `lockstep-mix` at 8, 16 and 40 seats, and the host
  upload bar on two input mixes over 5 minutes: 40 seats on the order-driven mix and 16, 24 and 40 seats on the
  action mix (the bar is stated through 24 seats there). `cargo xtask net-soak` runs the same scenarios as the
  `lockstep-mix`, `lockstep-mix+action` and `lockstep-mix+bots` profiles ([Net soak](net-soak.md)).
- `cargo test -p regia_net_soak --test lockstep_sessions -- --nocapture`: the session half over the real transport:
  4 seats on the `flappy` link (a 3 s outage every 20 s for every seat) for 70 s, with the fourth seat's long
  outage pinned at 12 s. The named profile's long outage is the removal timeout plus 2 s and ends the connection
  (ADR-8209); 12 s is past the frame log and inside the timeout. The short outages keep the seat and its frames;
  the long one passes the frame log, the host answers `SeatLagging` with a catch-up of its serialized simulation,
  and the seat returns with its seat id. Every seat ends in step, nobody removed, no desync.
- `cargo test -p regia_net_soak --features desync-inject --test lockstep --test lockstep_procs`: forced divergence. A
  seat's (or the host's) simulation is perturbed through the test-only fault hook, in process on the impaired network
  and with one real server process and 2, 3 and 4 real seat processes on loopback UDP (`lockstep_bot`); the detector
  must name the seat, the checkpoint and the first diverged tick. The hook is in a build exactly when the
  `desync-inject` feature is named (`regia_net_soak::DESYNC_INJECT`); nothing else enables it.
- `cargo xtask net-soak --profiles lockstep-mix --clients 40 --seconds 300` (add `--light` to skip the heap figure):
  the same match through the soak's plan, with `lockstep_upload` and `desync_zero` in `summary.md`
  ([Net soak](net-soak.md#lockstep-runs)); `lockstep-mix+action` is the action input mix and `lockstep-mix+bots` is the wander-fire bot mix (40 seats, 600 s in the gate; ADR-8409). A two-machine UDP recipe is `cargo xtask net-soak --two-host HOST_A HOST_B` ([Two hosts](net-soak.md#two-hosts)).
- `cargo test -p regia_net_soak --test lockstep_golden`: the cross-architecture pin. Run it on every platform; the
  digest must be the same number everywhere.

### Per-system vectors

`regia_net_soak::vectors::drive_vectors` sends host-supplied fixed-tick inputs and per-system
state words through the lockstep driver. Use independently retained host fixtures to compare
serialized inputs and state hashes. Host game simulations and their content stay in the host repository.

## Rollback lockstep

Under `LockstepConfig::mode = LockstepMode::Rollback { max_rollback_ticks }` (spec 120 § 7.7, ADR-8361;
`LockstepConfig::rollback(60)` is the preset: delay 1-3 ticks, window 8, presses cleared for a missing input) a seat
does not wait for frames. A `regia_net::lockstep::RollbackRunner` steps the seat's game state on the seat's own
clock with predicted inputs (its own input as sampled; every other seat's last input with its presses cleared; every
seat absent on a gap tick), at most the window past the newest frame, and replays from the first tick whose real
inputs differ when the frame arrives. Only confirmed ticks are hashed and voted on, so the quorum (§ 7.6) sees the
strict match's states. The host holds a frame for a live seat's input for up to twice the window: an input is waited
for, not dropped. A seat whose median input arrives more than the window late (its round trip is longer than the delay
plus the window plus its clock lead cover) is not held for: holding could not bring most of its inputs in and would
make every other seat wait at its window's edge. That seat's inputs are merged late, so it alone pays for its link
(`seats[].hold_released` on the host's row; ADR-8855, KI-NT-038). `LockstepConfig::release_slow_seat_hold = false`
keeps the pure hold: every seat waits for the slowest. `LockstepConfig::rollback_seat_lead = true` (default off) lets a
released seat whose clock lead is used up stamp its inputs ahead, up to `max_extra_lead_ticks` (at most the delay plus
two windows), so they reach the host before their frames; that seat pays in local input latency instead (ADR-14246).
The host's row shows that lead as `seats[].extra_lead_ticks`; with the seat's inputs on time again,
`seats[].hold_released` goes back to false and `seats[].inputs_late_merged` stops rising.

A seat's `net.lockstep` row adds (a host reports `rollback_window_ticks` only):

| Field | Meaning |
|---|---|
| `rollback_window_ticks` | The window, ticks; `0` in strict mode. |
| `rollbacks`, `rollback_ticks_max`, `rollback_ticks_replayed` | Frames whose real inputs differed from the prediction (each replayed from the first such tick), the deepest replay (never more than the window), and the ticks replayed in total. |
| `ticks_predicted`, `predictions_confirmed` | Ticks stepped ahead of the frames, and predicted ticks a frame confirmed without a replay. |
| `window_stalls`, `ahead_ticks` | Application frames in which the seat's clock was past the window and it waited for a frame; how far ahead of its newest frame it is now. |
| `local_input_lag_ticks` | `[fewest, most]` ticks between sampling a local input and stepping it: the input delay the player feels. With a fixed delay both are the delay. |
| `clock_lead_ticks` | How far the seat's clock runs ahead of its first frame's arrival (negative: behind), as the clock sync steered it so its median input reaches the host on time; at most the window either way. |

```text
expect net.lockstep {"endpoint":"seat0"}: endpoints[0].rollback_ticks_max <= 8
expect net.lockstep {"endpoint":"seat0"}: endpoints[0].local_input_lag_ticks[1] <= 3
expect net.lockstep {"endpoint":"host"}: endpoints[0].desyncs == 0
```

A rising `window_stalls` on one seat means its link's round trip is longer than the delay plus the window cover: raise
the delay (`max_delay_ticks`) or play strict lockstep. The other seats do not wait for it once the host has released
the hold for it. `a_seat_whose_inputs_miss_the_window_is_not_held_for_and_the_other_seat_runs_free`: a 450 ms uplink;
in the last six seconds the other seat waits at its window on under 1 % of its frames and no frame is built more than
two ticks late. The tests: `cargo test -p regia_net --lib lockstep::tests::rollback` (a
fighting-style sample on the virtual-time rig, its confirmed state against a lockstep reference) and
`cargo test -p regia_net_soak --test lockstep_rollback` (two seats on `transatlantic` at delays 1, 2 and 3 against the
reference stepped offline from the input scripts; four seats on `bad-wifi` for ten minutes without a desync).

## Start from a save

A lockstep host can open on a save at stepped tick `T` (`LockstepHost::start_from_save`, ADR-10403).
The start record rides the existing catch-up as game bytes. Frame `T + 1` is built only after
every expected voter has sent a world hash and a record tag and those agree with the save.
`net.lockstep` on that host reports:

| Field | Meaning |
|---|---|
| `start_votes` | How many start votes have arrived. Zero when this session did not start from a save. |
| `start_tick` | The saved tick, or null. |
| `start_vote_state` | `pending`, `agreed`, `mismatch`, `timeout`, or empty when this session did not start from a save. |

```text
expect net.lockstep {"endpoint":"host"}: endpoints[0].start_vote_state == "agreed"
expect net.lockstep {"endpoint":"host"}: endpoints[0].start_tick == 40
```

A seat in the minority on the world hash or the record tag is reloaded from the save. A host in
the minority ends the start with `match_save_state_mismatch`. A start that has not agreed by its
deadline (the larger of `timeout.start_grace_ms` and `timeout.timeout_ms`) ends with
`match_save_start_vote_timeout` and `start_vote_state` `timeout` (ADR-10613). An envelope version
other than 1 is not world bytes. See [Match saves](match-saves.md) for `match.save` and `match.load`.

## Multiplayer pause

With a pause policy set (`LockstepHost::set_pause_policy` and `LockstepSeat::set_pause_policy`, the same
`regia_rules::pause::PausePolicy` on every peer; spec 124 § 8, ADR-11575), the match pauses on one agreed step. A seat
sends its pause input with `LockstepSeat::send_pause_ctl`, and the host's own input goes through
`LockstepHost::pause_ctl`. The host stamps each input into the control section of the frame it takes effect on
(`LockstepFrame::control`). Every peer applies a frame's control records on that frame's step, then steps the ledger.
The world steps only while the ledger runs: the game asks `world_ran()` after each frame and skips its world step when
it is `false`. A resume with a 3 s countdown at 60 Hz restarts every world 180 steps after the frame that carried the
resume. The ledger digest is folded into the vote hash, so a peer whose ledger differs is a desync, and the probe
names the `pause_ledger` subsystem. A catch-up carries the ledger as an engine section after the game's state, and so
does the quorum repair's state transfer. The source of a repair sends `pause_section_at(tick)` after its state, and
the repaired seat calls `LockstepSeat::load_resync_sections` before it replays the frames after the checkpoint. That
replay asks `world_ran_on(tick)` for each replayed frame, not `world_ran()`, which answers for the live edge only. The
events of the replayed frames are not raised again. When the repair changed the seat's phase (its ledger had diverged),
`drain_pause_events()` then restates the phase the seat now holds: `Paused`, `CountdownStarted` with the ticks left, or
`Resumed`. A host migration resumes the match still paused, and a resume countdown the host loss interrupted restarts
in full. The new host drops the events of the frames it rolls, because its seat raised them already: a game that runs
the new host in a fresh process reads the phase from `pause_ledger()`.

`net.lockstep` gains a `pause` object on every endpoint with a policy:

```json
"pause": { "phase": "paused", "step": 812, "ledger_digest": 1234567890 }
```

| Field | Meaning |
|---|---|
| `pause` | Absent or null without a policy. `phase` is `running`, `paused` or `countdown`; `step` is the last frame step the ledger stepped; `ledger_digest` is `PauseLedger::digest()` at that step (equal on every peer). |

Refusal codes: `pause_policy_off` (an input with no policy set), `pause_rate_limited` (more than 8 inputs queued for
one seat, or more than the seat's rate bucket holds: the host refuses them before they take a frame slot),
`pause_policy_mismatch` (a seat's policy hash differs from the host's: the seat is removed). The ledger's
own refusals (`pause_no_right`, `pause_budget_count`, ...) arrive as `PauseEvent::Refused` from `drain_pause_events()`.

```text
expect net.lockstep {"endpoint":"host"}: endpoints[0].pause.phase == "paused"
```

How to verify (`crates/regia_net/src/lockstep/pause_tests.rs` and `migration_tests.rs`, seeded virtual time):
`lockstep_pause_on_one_step`, `lockstep_ledger_divergence_is_a_desync`, `lockstep_request_routing`,
`lockstep_join_while_paused`, `match_flow_pause_over_frames`, `lockstep_rehost_while_paused`,
`lockstep_repair_carries_the_ledger`, `lockstep_repair_restates_the_pause_phase`,
`pause_frame_slots_rotate_across_frames` and `pause_rate_refusals_hold_no_frame_slot`.
