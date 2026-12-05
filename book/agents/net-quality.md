# Net quality (agents)

What a `regia_net` endpoint knows about each link, graded for a HUD's connection icon and for the game's own decisions
(spec 120 § 13, ADR-8182, ADR-10450, ADR-10518): `net.quality`, the `grade` of every [`net.peers`](net.md) row, the client's `quality` in
`net.status`, and the `regia_net::stats` operator rows of a dedicated server.

## `net.quality`

| Param | Type | Meaning |
|---|---|---|
| `endpoint` | string, optional | Endpoint label (`net.status` lists them); all endpoints when omitted. |
| `peer` | integer, optional | Keep only this server peer's row. |

```json
{ "endpoint": "server" }
→ { "limits": { "good": { "rtt_p95_ms": 150.0, "loss": 0.02, "inputs_missing": 0.005, "rtt_mad_ms": 6.0, "arrival_core_ms": 12.0, "transit_mad_ms": 5.0, "late_ratio": 0.2, "gap_ratio": 0.2 },
                "fair": { "rtt_p95_ms": 300.0, "loss": 0.05, "inputs_missing": 0.02, "rtt_mad_ms": 12.0, "arrival_core_ms": 24.0, "transit_mad_ms": 10.0, "late_ratio": 0.55, "gap_ratio": 0.55 } },
    "endpoints": [{ "label": "server", "role": "server", "grade": null, "interrupted": false, "quality": null,
      "peers": [{ "id": 1, "name": "ada", "grade": "fair", "interrupted": false,
        "quality": { "rtt_ms": 41.2, "rtt_p50_ms": 39.0, "rtt_p95_ms": 74.0, "rttvar_ms": 9.8, "jitter_ms": 10.4,
                     "loss_out": 0.031, "loss_in": 0.0, "loss_recv": 0.029, "queue_delay_ms": 0.0,
                     "send_allowance_bps": 61440, "sent_bps": 4200, "input_margin_p5": 2,
                     "inputs_late": 0.0, "inputs_missing": 0.0, "rtt_mad_ms": 8.0, "arrival_core_ms": 14.0, "late_ratio": 0.31, "gap_ratio": 0.0,
                     "transit_mad_ms": 7.6, "transit_samples": 288,
                     "grade": "fair", "interrupted": false } }] }] }
```

A client endpoint answers its link to the server in `grade`, `interrupted` and `quality` (null before it connects) with
an empty `peers` list.

### The signals

| Field | Meaning |
|---|---|
| `rtt_ms`, `rttvar_ms` | Smoothed round-trip time and its variation (RFC 6298 `SRTT`, `RTTVAR`). |
| `rtt_p50_ms`, `rtt_p95_ms` | Median and 95th percentile of the raw round-trip samples of the last 10 s. |
| `jitter_ms` | One-way interarrival jitter of what the peer sends (RFC 3550 § 6.4.1), from the server's stamp in each tick sync (client) and the client's clock record every 250 ms (server). |
| `loss_out` | Loss on what this end sent, from its acknowledgments, last 10 s. |
| `loss_in` | Loss on what this end sent as the peer measured it: on a client the upstream loss the server reports in its input feedback. `0` on a server (clients send no loss report). |
| `loss_recv` | Loss on what this end received, from packet numbers, last 10 s: the downstream for a client, the upstream for the server (the value it reports to the client). |
| `input_margin_p5` | The server-measured 5th percentile input arrival margin, ticks. |
| `inputs_late`, `inputs_missing` | Fractions of simulated ticks over the last 10 s whose input arrived late or not at all (server-measured; a client reads them from the feedback). |
| `queue_delay_ms`, `send_allowance_bps` | The rate controller's queueing delay over the minimum RTT in its latest round and the rate the game's own traffic may use now (spec 120 § 4.2; `send_allowance_bps` is 4294967295 with the controller off). |
| `sent_bps` | What this end sent over the last second, bytes per second. |
| `rtt_mad_ms` | Mean absolute deviation of the raw round-trip samples in the 10 s window, milliseconds. `0` until the window holds 16 samples. This is the window's own figure, not `rttvar_ms`. |
| `arrival_core_ms` | Width of the shortest interval that covers half the gaps between accepted packets, milliseconds. A gap over 80 ms is silence or a handshake hole and is not a sample. `0` until 32 kept gaps, so one short mode cannot be the whole half. A side that sends little still has this width from what it receives: a round-trip sample is one per acknowledgment of the largest packet. |
| `transit_mad_ms` | Mean absolute deviation of the one-way transit of what this end received, last 10 s, milliseconds (the downstream on a client, the upstream on the server): the poll that read a packet minus the peer's clock when it left (each acknowledgment frame that names the peer's newest arrival carries that arrival's time and how long the peer held it). The sender's schedule (a 10 Hz sender, a burst, an idle player) and the way back are not in it, and this host's own poll grid comes out (Sheppard's correction: a server polling at its 30 Hz tick does not read its 33 ms grid as jitter). `0` until 16 samples. |
| `transit_samples` | Transit samples in the window. From 16 on, `transit_mad_ms` stands for `rtt_mad_ms` and `arrival_core_ms` in the grade: those also hold a host's poll wait and the sender's schedule. |
| `late_ratio` | Fraction of those samples later than the window's minimum by 24 ms (jitter, a delayed acknowledgment, or a retransmission whose round trip ran long). |
| `gap_ratio` | Fraction of clock-stamp gaps longer than the median gap by 40 ms (an inter-arrival gap, or the wait after a burst). |

Loss fractions read `0` until the window holds 67 resolved packets (so one lost packet never reads as a loss rate past the `good` band). The grade treats a loss fraction as 0 until four losses have a Wilson score lower bound at z = 2 that clears 75 % of the `good` loss limit, so two losses in a short window cannot show `fair`; or until both directions together hold at least three losses whose Wilson lower bound clears 0.5 % (a clean link loses about 0.2 %), so a 5 % loss shows within the first seconds although each direction alone has too few packets; a direction then grades on its raw fraction from 16 packets. A packet that left before the peer's first acknowledgment and was lost raced the handshake: the reported `loss_out` counts it, the grade does not. The reported fraction stays the raw ratio. An echoed `loss_in` between the 2 % and 5 % limits does not move the grade: that echo has no sample count, and the end that counted the packets grades it. Input fractions read `0` until the window holds 30 ticks. The grade counts on the server only the missed ticks of a live input stream (a run a newer input closed within 32 ticks), and a client that handed the transport no input for 250 ms grades no missing inputs for the next 10 s: an idle player is not a bad link. The reported fractions stay the server's counts. `late_ratio` and `gap_ratio` read `0` until the window holds 16 samples and a Wilson score lower bound at z = 2 clears 75 % of the `good` limit, so a few late packets or one long gap publish nothing. `rtt_mad_ms` reads `0` below that same count. `arrival_core_ms` reads `0` until 32 gaps of at most 80 ms.

### The grade

| Grade | When |
|---|---|
| `good` | RTT p95 under 150 ms over the steady part, loss (the worst of `loss_out`, `loss_in`, `loss_recv`) under 2 %, missing inputs under 0.5 %, `transit_mad_ms` under 5 ms (or, with fewer than 16 transit samples, `rtt_mad_ms` under 6 ms and `arrival_core_ms` under 12 ms), `late_ratio` under 20 %, `gap_ratio` under 20 %. |
| `fair` | RTT p95 under 300 ms over the steady part, loss under 5 %, missing inputs under 2 %, `transit_mad_ms` under 10 ms (or `rtt_mad_ms` under 12 ms and `arrival_core_ms` under 24 ms), `late_ratio` under 55 %, `gap_ratio` under 55 %. |
| `poor` | Over a `fair` limit. |
| `interrupted` | The peer is silent past `interrupt_ms` (spec 120 § 10.2). |

"Over the steady part": the RTT limits read `rtt_p95_ms` minus `rtt_p50_ms`, the median counted up to 500 ms. A steady
600 ms satellite path is `good` (spec 120 § 1.1 keeps play through 650 ms); a steady 650 ms path is `fair`, 800 ms is
`poor`, and a p95 150 ms over a short median is `fair`.

Each boundary is a Schmitt trigger: a worse grade starts when a signal passes its limit and shows after 500 ms in which
the counted signals (RTT, loss, missing inputs) stayed past 75 % of it and the spread signals (`transit_mad_ms`,
`rtt_mad_ms`, `arrival_core_ms`, `late_ratio`, `gap_ratio`) past the limit itself (the grade shown is the strict one then); a better one shows after 2 s with every
signal under 75 % of the better grade's limits, so a signal sitting on a limit does not flicker the icon. A silent link
(nothing received since the last 250 ms sample) moves no grade: silence is `interrupted`'s to judge. `interrupted` shows at once, once per outage,
and the grade from before the outage comes back with the restore; the loss windows restart 1 s after it, so packets
lost inside the outage do not count against the link. The endpoints raise `ServerEvent::QualityChanged { peer, from,
to }` and `ClientEvent::QualityChanged { from, to }` on each change.

### Errors

| Code | When |
|---|---|
| `net_unknown_endpoint` | `endpoint` names no published endpoint. |
| `peer_unknown` | `peer` is not a peer of any listed endpoint. |

## Why does the game feel bad?

1. `net.quality` for the client: is the grade `fair` or `poor`, and which signal is over its limit?
2. `loss_in` high, `loss_recv` low: the upstream loses packets (the player's upload). The reverse: the downstream.
3. `rtt_p95_ms` high with `rtt_p50_ms` low, or `transit_mad_ms` / `late_ratio` / `rtt_mad_ms` / `arrival_core_ms` over the limit while RTT p95 is still under 150 ms: the round trips or the packet spacing spread (Wi-Fi jitter) before a loss fraction can say so. `transit_mad_ms` is the leg this end receives (downstream on a client); `gap_ratio` says the stamps themselves arrived in bursts.
4. `inputs_missing` or `inputs_late` above zero with clean loss: the inputs arrive too late; see the input lead in
   [Net input](net-input.md).
5. `net.status` `totals.socket_drops` above zero: this machine's socket refused datagrams (a full send buffer); they
   are not counted in `datagrams_out`.

## Operator rows (`regia_net::stats`)

A dedicated server (`regia_net::server_host`) writes a tracing row to the target `regia_net::stats` every 10 s per peer
and a server row every 60 s; clients write none. Addresses read `redacted` unless the host sets
`StatsConfig::show_addresses`.

```text
peer=1 addr=redacted grade=fair rtt_p50_ms=39.0 rtt_p95_ms=74.0 jitter_ms=10.4 rttvar_ms=9.8 loss_out=0.0310 loss_in=0.0000 loss_recv=0.0290 margin_p5=2 inputs_late=0.0000 inputs_missing=0.0000 sent_bps=4200 recv_bps=1900 late_ratio=0.3100 gap_ratio=0.0000 rtt_mad_ms=8.0 arrival_core_ms=14.0 transit_mad_ms=7.6
server ticks=1800 tick_step_ms_p50=0.410 tick_step_ms_p95=0.620 tick_step_ms_p99=0.900 loop_ms_p50=0.700 loop_ms_p95=1.100 loop_ms_p99=1.600 rss_bytes=48230400 peers_good=7 peers_fair=1 peers_poor=0 peers_interrupted=0 sent_bps=33600 recv_bps=15200
```

`rss_bytes` is `unknown` off Linux and Android. Filter them with `RUST_LOG=regia_net::stats=info`.
