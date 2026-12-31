# Net input (agents)

How a `regia_net` client's per-tick input reaches the server's tick driver, what limits apply to large inputs, and
how to read it in `net.status` (spec 70 § 6.9, ADR-7896). There is no separate method: the counters are in the
`totals` of each endpoint that [`net.status`](net.md) reports.

## The two lanes

`NetClient::send_input(tick, input)` picks the lane by size:

| Input (encoded) | Lane | Redundancy | On loss |
|---|---|---|---|
| Whole remembered history fits one datagram | unreliable, one bundle | every remembered input (`input_redundancy`, default 8) | the next send repeats it |
| Larger inputs, each one fits a datagram | unreliable, up to 4 bundles per send, newest first | as many as fit; a 548-byte input has 8 ticks of cover per send | a later send repeats it |
| One input larger than a datagram, up to 16 KiB | reliable, fragmented by the channel | resent until acknowledged | arrives one resend timeout later, intact, on its tick |
| Over 16 KiB | refused: `SendError::TooLarge`, nothing changes | | |

One datagram holds 1153 bytes of bundle on a sealed link at the default 1200-byte packet cap (`input_bundle_budget`).
A refused send leaves the client's input history as it was; the next `send_input` works as usual.

## Reading it

```json
{}
→ { "bridge": true, "endpoints": [{ "label": "client", "role": "client", "state": "connected",
    "totals": { "datagrams_out": 3120, "malformed": 0, "input_bundles_trimmed": 412, "reliable_inputs": 3, ... } },
    { "label": "server", "role": "server", "totals": { "malformed": 0, "reliable_inputs": 3, ... } }] }
```

- `input_bundles_trimmed` (client): sends whose first datagram could not hold the whole history. Growing steadily means
  the inputs are large; each input still goes out several times, but a burst of loss longer than the cover drops ticks
  (the server's `missed_input_ticks` in `net.peers` shows it).
- `reliable_inputs`: on a client, inputs sent on the reliable lane; on a server, the ones it accepted. A server count
  below the clients' sum means inputs were refused or arrived after their tick was simulated.
- `malformed` (server): a refused reliable input. The server raises `ServerEvent::Rejected` for that peer (ADR-7892):
  `input_too_long` for an input over 16 KiB (the peer is disconnected with `protocol_error`), `input_malformed` for
  one that does not decode as the game's input type (one malformed point), `unknown_lane` for the reliable input lane
  on the unreliable channel. A correct client sends none of them.

## Input timing: feedback, clock and lead (ADR-8077)

The server tells each player how its inputs arrive (spec 120 § 6.4), and the client stamps its inputs from that
(§ 9.1, § 9.2). A client cannot see that its inputs are late when only the downstream queues (a bulk download on the
same home link): its tick syncs arrive late, so its estimate of the server tick lags. Only the server can say so.

- **Feedback.** With every tick sync (250 ms) and at once (at most once per tick) after a late or missing input, the
  server sends a `LinkFeedback`: newest contiguous input tick, arrival margin p50 and p5 over the last 2 s (the input's
  tick minus the server's next tick when its first copy arrived; negative means late) and the input tick that set the
  p5 (`margin_p5_tick`), `inputs_late`,
  `inputs_missing`, `inputs_too_far_ahead`, the upstream loss it measured, and its `input_buffer_ticks`. Players that
  have sent no input yet, and spectators, get none.
- **What the acknowledgment means.** The newest contiguous input tick acknowledges every tick the server simulated,
  whether or not that tick's input arrived: a tick simulated without its input (late or lost in every copy) counts as
  acknowledged, and the client never sends that input again. A one-shot action (a single-tick button press) carried
  only in the tick's input can therefore be lost. Repeat it in the following inputs until the game's own state shows
  it consumed, or send it reliably; see
  [One-shot inputs](../user-guide/networking.md#one-shot-inputs-and-the-input-acknowledgment-partner-request-r89).
- **Clock.** `estimated_server_tick` comes from the least delayed of the last 8 tick syncs plus half the round trip. It
  runs up to 5 % fast or slow toward a new offset and steps forward only when more than 8 ticks behind
  (`clock_resyncs`). It moves backward only after the server fell silent while the client was polling: when a tick sync
  follows a gap (less the client's own poll gap) longer than the one before by more than 8 ticks (a server that stalled
  and skipped its ticks instead of catching up), the estimate steps back to the server's tick on the third sync after
  the silence, judged on the post-silence syncs alone, when those syncs hold a steady offset rather than draining a
  queued burst and the server's tick runs behind the estimate by more than 8 ticks; the step is at most the silence
  (`NetClient::clock_steps_back`, `net.stats` `clock_steps_back`, ADR-14458, ADR-15913, ADR-16146). A 2 s or 7 s
  stall is met about 0.5 s after the server resumes (it was not met for the whole 6 s after the stall before). Syncs
  queued while the client was not polling coalesce in one poll and do not step back. A round trip that grew by more
  than half of 8 ticks across the gap, measured both with the client's own uplink queue taken off and as the larger of
  the smoothed and the latest round trip, is a queue on the way down, not a silent server, and slews as before. After
  a step back or a re-anchor to or before a tick `due_input_ticks` already returned, it restarts at the new target and
  the client forgets its inputs, arrivals and in-flight bundles from there, so each of those ticks takes a fresh input
  and inputs resume within a frame or two. The server keeps the first input of a tick it still holds. A client that
  tracks its inputs on the rule that a tick is returned once connects with
  `ClientConfig::restamp_after_clock_step` off (default on; ADR-17262): nothing is returned again, and no input is due
  until the target passes the last tick already returned.
  `due_ticks(now)` returns the same ticks with a `redelivered` flag, true for a tick this connection handed out before
  ([Ticks due again](#ticks-due-again-after-a-clock-step-adr-20133)).
  Until the connection has measured a round trip of its own, the round trip is the handshake's: the shortest of its
  legs, each counted from a flight's first send to the last `receive` that did not hold the answer, less one tick for
  the server's wait (ADR-10096). So the estimate is on the server's tick from the accept on, on any path; before, it
  was the whole one-way delay behind until the first round trip came back (45 ticks for 3 s at 1,500 ms one way).
  When consecutive tick syncs show the server itself ticking below nominal (`feedback::CLOCK_RATE_SLOW_THRESHOLD`,
  0.90 — for example a CPU-starved listen host taking 130-500 ms frames at 15-20 Hz instead of 60 Hz; ADR-16869), the
  filter tracks the server's observed tick rate (`NetClient::clock_rate`, `net.stats` `clock_rate`), holds at `0x`
  without stepping backward while the server is behind (`NetClient::clock_rate_state`, `net.stats`
  `clock_rate_state`: `"nominal"`, `"slowed"`, or `"holding"`), bounds `due_input_ticks` to the reachable horizon
  above the newest confirmed server tick, and recovers smoothly to `1.0x` once nominal syncs return (draining
  stall-era samples so recovery does not jump forward). Server-stamped sync intervals isolate host slowdown from
  downstream network jitter and bufferbloat.
- **Lead.** `input_lead_ticks()` aims for a p5 margin of at least one tick: it rises at once by the deficit, falls by
  one tick after 5 calm seconds and stays two ticks inside the server's input buffer. Before the server's first
  feedback it is two ticks, two measured jitters and the path's one-way delay as the handshake measured it (half its
  shortest round trip less the server's tick, ADR-10096), so the first inputs of a slow path are stamped for ticks they can still reach: the server has them in
  time one one-way delay after the connect (1.56 s at 1,500 ms one way; it was 4.73 s, and the lead then sat at the
  buffer's cap of 62 ticks where 48 are needed). `due_input_ticks(now)` returns
  the ticks to send inputs for, so a raised lead or a clock step leaves no gap. When the p5 margin goes below zero the
  client raises `ClientEvent::InputsLate { margin_p5 }` once per late spell. When the feedback's
  `inputs_too_far_ahead` grows, the lead comes down at once by half the measured spare over the target margin (at least
  a tick; half the lead when no input of the window set a margin), not a tick per calm window (ADR-11177): a thin
  link's connect queue had left it at the buffer's cap, and every input was refused for minutes once the queue drained.
- **Redundancy (ADR-8312).** Each input packet repeats the newest inputs the server has not acknowledged
  (`newest_contiguous_tick`), up to `input_redundancy` (default 32, a whole bundle). A measured loss that needs more
  copies for 0.1 % residual loss raises a lower setting (`input_copies`: `ceil(log 0.001 / log loss)`, 3 at 5 % loss);
  an input that needs its own bundle is repeated in older bundles until it rode in that many datagrams (at least 2). A
  skipped or repeated tick keeps the history (a repeated tick keeps its first input). A game codec may code each input
  against the one before it in the bundle (`NetCodec::encode_delta` / `decode_delta`; the default writes the full
  value).

- **Send cadence on a thin uplink (ADR-11160).** Every input send costs a datagram, and its headers alone (IP and
  UDP, the endpoint header and seal, the packet header: about 71 bytes) took a quarter of a 64 kbit/s uplink at 30 Hz.
  While the uplink's measured capacity (what the path delivered while it was full: the uplink trim's carried rate or the
  rate controller's bottleneck estimate) is under what one datagram per tick needs at 15 % of it, the client sends its
  inputs every second tick (`input_send_interval` 2, `regia_net::tick::InputCadence`): each send carries both ticks'
  inputs, so the headers and the redundancy are paid once for two ticks, and its acknowledgments ride the same
  datagrams (`link.ack_ride_ms`). The odd tick's input arrives one tick later; the steered lead absorbs it. A low rate
  target alone never lengthens the interval (a client that sends little is cut to little after any queue); the interval
  returns to 1 once the capacity reading and the target have both carried it with 25 % to spare for 5 s. A game that
  stops handing over inputs still gets its last one sent: a flush sends a held input once it has waited its tick.
  The capacity reading is packet dispersion: two datagrams that left in one poll arrive a serialization apart at
  the server, and the arrival stamp every acknowledgment frame carries shows the spread (the largest sample of 10 s).
  On a path too fast for the connect train's narrow verdict, the train's own spread is a sample too (ADR-16242): on a
  jittery link a pair of small input datagrams measures the jitter, and the train of full datagrams keeps the reading
  at the path's rate. An untrimmed input send rate over 80 % of a delivery probe's packet-train rate (a narrow-path
  measurement) trims the redundancy at once; over 80 % of a passive dispersion reading alone, it trims only behind a
  standing queue (a queue delay of 25 ms or more; ADR-16164), so 256-byte inputs at 20 % random loss each way miss no
  tick. `net.stats` `uplink_trims_unconfirmed` counts the input sends where a passive reading was held back this way (a
  number on a datagram client, null elsewhere).
- **Inputs at the join (ADR-16146).** While the delivery probe (ADR-13198) waits for the join's acknowledgments it
  holds replication, not the essential class: an input bundle lives one tick, so a held bundle too large for the
  essential floor expired unsent and its older inputs were lost. Essential data leaves whenever the wire deadline and
  both buckets allow it.
- **Acknowledged by their datagram (ADR-11160).** A bundle whose datagram the server's transport acknowledged
  arrived, so its inputs leave the history (`unacked_inputs` falls) a round trip after they were sent, without waiting
  for the next feedback (every 250 ms); the feedback still acknowledges the rest.
  The delivery bookkeeping retains at most 64 ticks, including at the final `u64` tick. A refused send that rolls
  back a tick-number restart restores those deliveries with the input history, so they are not repeated
  (`input_timing.unacked_inputs`; ADR-11288).
  A bundle spends a redundancy copy only once the connection accepts it: queue backpressure on a newest or older
  bundle leaves those inputs' remaining copies intact (ADR-11288).
- **The clock on a queued uplink (ADR-11160).** The tick estimate adds the path's one-way delay to the least-delayed
  tick sync; a standing queue (25 ms or more) that the client's own packets meet on the way out comes off the round
  trip first, so `estimated_server_tick` (and every age read from it) no longer runs ahead by half of it.
- **The clock after a queued connect (ADR-11505).** The standing uplink queue comes off the round trip down to the
  smaller of the minimum round trip and the handshake's: at a thin link's connect the minimum round trip has itself
  waited in a queue. When the estimate is more than a tick ahead of its target because the one-way delay it was
  anchored or stepped with has since fallen by more than 8 ticks, it comes back at half speed
  (`feedback::CLOCK_FAST_SLEW`) instead of 5 %, still never backward. A sync that only arrives later slews at 5 % as
  before. On thin-bloat (2 s queues) the snapshot age p95 falls from about 766 ms to
  100-200 ms on 20 of its 22 clients (366 and 733 ms on the other two); three clients still have stall seconds (1, 3
  and 4 s).

`net.status` reports it for a client under `input_timing`, and `net.peers` under each player's `input_feedback`:

```json
{}
→ { "endpoints": [{ "label": "client", "role": "client", "state": "connected", "tick": 18311,
    "input_timing": { "lead_ticks": 6, "clock_resyncs": 0, "late_spells": 1, "unacked_inputs": 14, "input_copies": 2,
      "input_send_interval": 1,
      "feedback": { "server_tick": 18305, "newest_contiguous_tick": 18310, "margin_p50": 5, "margin_p5": 3,
        "margin_p5_tick": 18296, "margin_samples": 60, "inputs_late": 41, "inputs_missing": 44, "inputs_too_far_ahead": 0,
        "upstream_loss": 0.01, "input_buffer_ticks": 64 } }, ... }] }
```

Read it this way: `margin_p5` at or above 1 means inputs arrive with a tick to spare; `inputs_missing` growing while
`margin_p5` is fine means loss bursts longer than the lead (inputs are repeated until acknowledged, so only a burst
that outlasts the lead loses them; `unacked_inputs` near 64 says the feedback is not getting through); a large
`lead_ticks` with `upstream_loss` near 0 means the downstream path is queued (bufferbloat on the player's link), not the
uplink; `inputs_too_far_ahead` growing means a client stamping past the server's buffer. To see it react, apply a
conditioner with delay on the server side only (`net.conditioner_set` on the server's label with
`{"config": {"enabled": true, "delay_ms": 300}}`): the client's `late_spells` counts one, `lead_ticks` rises and
`inputs_missing` stops growing within about a second.

## Example: a large order

A game sends a 4 KiB order on tick 410 between small inputs. Step the game with `play.step`, then read `net.status`:
the client's `reliable_inputs` is 1, and once the server simulated tick 410 its `reliable_inputs` is 1 as well and
`net.peers` shows no new `missed_input_ticks` for that player. Under a lossy conditioner (`net.conditioner_set` with
`{"profile": "wan", "config": {"loss": 0.1}}`) the order may arrive a resend later but still on tick 410, as long as
the client stamped it far enough ahead of the server's tick.

## Limits

- `MAX_RELIABLE_INPUT_BYTES` = 16 KiB per input; `MAX_INPUT_BUNDLES_PER_SEND` = 4 datagrams per send; at most 32
  inputs in one bundle.
- The server buffers at most `input_buffer_ticks` (64) future ticks per peer, so reliable inputs hold at most 1 MiB per
  peer. Inputs for ticks already simulated, or beyond the buffer, are dropped.
- A reliable input waits behind earlier reliable messages and holds later ones while a lost fragment is resent.
- Wire version 4 (input feedback, ADR-8077): a client or server built before it is refused at the handshake with
  `protocol_mismatch`.

## Errors

No method of its own, so no error codes. A malformed feedback record (loss over 100 %, an input buffer of zero ticks)
is counted in the client's `totals.malformed` and ignored. `send_input` returns `SendError::TooLarge { len, max }` for an input over
16 KiB, `SendError::Backpressure` when the reliable window is full, and `SendError::NotConnected` before the accept.

## Held inputs and first copies (ADR-11303)

At `input_timing.input_send_interval = 2`, a held input still needs its first
transmission. Redundancy trimming preserves that input together with the next
one when their bundle fits. If the pair cannot share a datagram, the held
input queues before the next sample is recorded; queue refusal retains it.
An input larger than one datagram enters the reliable input lane immediately.
A refused flush keeps its held input for retry. The existing `net.status`
input timing and bundle counters, and server `net.peers` feedback, expose this
path; there is no new method or error code.

Deterministic checks in `regia_net`'s client tests decode the received input
ticks and payloads for a held large input, a pair needing separate datagrams,
an oversized reliable input, refusal of the next sample, and retry after flush
backpressure. These are
first-copy correctness checks; the unchanged `regia_net_soak --test thin_links`
verdict remains the playability acceptance.

The cadence measurement path itself is checked by
`client::tests::a_measured_packet_pair_selects_the_thin_input_cadence`: two
packets from one poll cross a counted link, their actual acknowledgment
frames provide the dispersion sample, and the client selects interval 2
and a 67 ms acknowledgment ride at 30 Hz without a forced cadence.

A held input also keeps the offset from its sampling frame for input-feedback
correction (ADR-11303). When `feedback.margin_p5_tick` names that input, the
lead controller uses its exact stamp rather than a neighboring tick's offset;
a later flush does not replace the sampling stamp. The check is
`client::tests::a_held_input_keeps_its_sampling_offset_for_feedback`, which
verifies the late event and the resulting one-tick lead correction.

Packet-pair capacity counts only acknowledged tracked wire bytes between
its witnesses (ADR-11303). A missing intervening packet may have been lost
before the bottleneck and cannot establish throughput.
`client::tests::a_missing_packet_does_not_inflate_the_packet_pair_capacity`
drops the middle of three packets, decodes the peer's real acknowledgment
frames, and checks the capacity and interval 2 selection.

Cadence holding also accepts the final `u64` tick: it compares the distance
from the last send without overflowing an interval endpoint. Check
`tick::tests::a_held_input_at_the_last_tick_does_not_overflow` (ADR-11303).

If a refused tick leaves a gap before the next accepted sample, the held
input queues first: nonadjacent ticks cannot share a contiguous bundle. A
refusal also preserves the cadence's last queued tick. Check
`client::tests::a_refused_input_gap_does_not_hide_the_held_first_copy`
(ADR-11303).

A loss probe that rules the loss random keeps the bottleneck estimate (ADR-11467). It keeps a confirmed
estimate (a second queue or a yielded minimum) as it is, and any other estimate as lapsed, so the sender at
its ceiling probes the path at once instead of growing past the link. A probe the path carries raises the
estimate by the delivered share of the rate it asked for. A probe holds the estimate only on a queue of more
than 5 ms plus twice the path's delay noise over its 10 ms allowance, so jitter alone does not pin a low
estimate. Watch `net.peers` `link.rate_target_bps` against the link's rate. Check:
`cc::tests::a_random_loss_verdict_keeps_the_bottleneck_estimate`,
`cc::tests::a_probe_raises_the_estimate_by_what_the_path_delivered` and
`connection::unify_tests::lossy_jittery_unlimited_links_keep_half_the_uncontrolled_rate`.

On a newly connected path the client requests arrival timestamps on a short packet train.
Those timestamps measure the uplink independently of delay on the return path. During the
measurement the client keeps its fresh inputs in one bundle. On a measured narrow uplink
an outstanding reliable order limits the bytes spent repeating older inputs. Its closing
fragment can share a departing input packet once the order has waited through a burst
and a full datagram's transmission time. Read
`input_timing.input_send_interval` and `link.ack_ride_ms` together to see the resulting
input and acknowledgment cadence. On the host, `net.peers` reports the snapshot producer's
allowance in bytes per second in `link.send_allowance_bps`. The full join, input and order checks run in
`regia_net_soak --test thin_links` (ADR-13198).

## Ticks due again after a clock step (ADR-20133)

After a server stall or `skip_ticks` the client's clock can step back, and the due input ticks restart at the server's
tick. Ticks the game already had are then due a second time, with fresh inputs. `NetClient::due_ticks(now)` marks them:

```rust
# fn frame<G: regia_net::NetGame, S: regia_net::DatagramSocket>(
#     client: &mut regia_net::NetClient<G, S>,
#     now: u64,
#     step_local: impl Fn(u64),
#     sample: impl Fn() -> G::Input,
# ) -> Result<(), regia_net::SendError> {
for due in client.due_ticks(now) {
    if !due.redelivered {
        step_local(due.tick); // once per tick
    }
    client.send_input(due.tick, sample())?; // every due tick
}
# Ok(())
# }
```

- Send the input of a redelivered tick. The server dropped the first one if it was stamped too far ahead, and keeps the
  first one if it still holds it.
- The flag covers one connection. A new connection, a resumed one included, starts with no tick marked.
- `ClientConfig::restamp_after_clock_step: false` stops the restart. No tick is due twice then, but no input goes out
  until the clock passes the last tick returned (880 ms after a 2 s stall, against 48 ms).
- `net.status` counts the repeats in a client's `input_timing.ticks_redelivered`. An excerpt after one 2 s stall:

```json
{"bridge": true, "endpoints": [{"label": "client", "role": "client",
  "input_timing": {"lead_ticks": 4, "clock_resyncs": 0, "ticks_redelivered": 52}}]}
```

A count that grows during a match means the server keeps stalling; `net.stats` `clock_steps_back` and
`input_timing.clock_reanchors` say which kind of step it was. Check: `cargo test -p regia_net --test due_tick_redelivery`.
