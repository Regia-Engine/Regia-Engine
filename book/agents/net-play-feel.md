# Net play feel (agents)

<!-- index: Play feel -->
<!-- index: Prediction | see: Net prediction -->

`net.play_feel` (ADR-17195) reads the player-felt netcode state and metrics of a live world: whether
client prediction is active, waiting, running under a rules/data mismatch, or disabled (with the
exact reason and both hashes), own-entity reconciliation snaps over 0.25 m, clean initial spawn
placements, proxy interpolation underruns and extrapolation time, remote-entity jitter, server input
loss, and post-stall recovery time. Guide topic `net-play-feel`.

The method is read-only. It opens no socket and changes no session or prediction state.

## Non-silent rules/data mismatch policy

Client prediction never turns off silently when local and host gameplay rules or content data hashes
differ:

1. **Default policy (`session.predict_on_rules_mismatch = true` in `config/net.ron`).** When a
   rules/data hash difference is marked safe for local prediction (same wire protocol and predicted
   component layout, differing only in tuning or data layers that server reconciliation corrects),
   own-entity prediction keeps running with local rules and reconciles and smooths against the
   server as usual. The client logs `net.prediction_rules_mismatch` once with both hex hashes and
   sets `prediction.state` to `active_rules_mismatch`.
2. **Opt-out or unsafe mismatch.** When `session.predict_on_rules_mismatch` is `false`, or when the
   game reports `safe_to_predict = false` (a structural mismatch where local prediction would
   corrupt state), client prediction stops running predicted ticks, continues stamping and sending
   inputs so the player can still act at full-RTT latency, applies authoritative server state
   directly, logs `net.prediction_disabled` once with both hex hashes and the reason, and sets
   `prediction.state` to `disabled`.
3. **HUD and agent visibility.** Game HUDs read the `PredictionStatus` resource and
   `PredictionStatusChanged` messages (also in `PredictionEvents.status_changed`). Agents read the
   same state via `net.play_feel`, `net.stats` (`prediction`), and `net.prediction`.

## Calling it

<!-- ignore-reason: the world and session belong to the running host -->
```rust,ignore
let feel = agent.call("net.play_feel", json!({}))?;
```

`{}` and `null` are accepted. Any parameter key or non-object value returns `play_feel_bad_params`
(a non-object value is rejected by the dispatcher as `F0002` before the handler runs).

```json
{
  "prediction": {
    "state": "active",
    "reason": "ok",
    "rules_mismatch": false,
    "rules_mismatch_safe": true,
    "local_rules_hash": null,
    "remote_rules_hash": null,
    "predict_on_rules_mismatch": true,
    "predicted_ticks_total": 180
  },
  "input_to_own_motion_latency_ticks": 0.0,
  "own_correction_snaps_over_25cm": 0,
  "own_correction_max_m": 0.0,
  "own_corrections": 0,
  "spawn_placements": 1,
  "remote_jitter_max_m": 0.0,
  "remote_jitter_p95_m": 0.0,
  "interp_underruns": 0,
  "interp_extrapolation_ms": 0.0,
  "interp_delay_ms": 33.3,
  "interp_dilated_frames": 0,
  "interp_hitches_detected": 0,
  "host_seat_lag_ticks": 0,
  "dropped_inputs": 0,
  "duplicated_inputs": 0,
  "stall_recovery_ms": null,
  "soak_report": null,
  "shared_base": null
}
```

When a server publishes `SharedBase` counters into `NetSharedBaseStats` (`SharedBase::publish_counters`
or `publish_stats`, ADR-17260), `shared_base` summarizes per-tick `steps`, `steps_total`,
`distinct_bases`, `distinct_bases_max`, `max_bases`, `fallbacks`, `fallbacks_total`, `encode_bytes`,
`encode_bytes_total`, `chain_reuses`, and `chain_reuses_total` across all published labels (see
[Net shared base (agents)](net-shared-base.md)).

## Prediction states

| `prediction.state` | `prediction.reason` | Meaning |
|---|---|---|
| `not_configured` | `not_configured` | No net input or predicted component is registered |
| `server_authority` | `server_authority` | Server or offline authority runs local commands directly |
| `waiting_for_server_state` | `awaiting_server_state` | Client prediction is configured and waiting for the first server state |
| `waiting_for_rtt` | `awaiting_transport_rtt` | First server state arrived; waiting for the transport's initial RTT sample |
| `active` | `ok` | Client prediction is running normally |
| `active_rules_mismatch` | `rules_hash_mismatch_predicting_local` | Client prediction is running with local rules while local and host hashes differ; server reconciliation corrects any divergence |
| `disabled` | `rules_hash_mismatch_disabled` or `rules_hash_mismatch_unsafe` | Client prediction is off; inputs still stream to the server and authoritative server state is applied directly |

## Errors

| Code | When |
|---|---|
| `play_feel_bad_params` | An unknown parameter key was passed. A non-object `params` value is rejected as `F0002`. |

## Checking it

- `cargo test -p regia_net --test play_feel -- --nocapture`: full listen-host + two-client play-feel
  harness covering rules mismatch, LAN, 110 ms RTT with jitter and loss, 20 fps uneven rendering,
  180 ms RTT with loss and reorder, and a 400 ms stall with recovery.
- `cargo test -p regia_agent_world --lib net_play_feel`: idle world, rules-mismatch active and disabled
  states with both hashes, published `PlayFeelMetrics`, and `play_feel_bad_params`.
- `cargo test -p regia_agent_world --lib net_predict`: prediction status fields on `net.prediction` and
  `net_not_running` error details.
- `cargo test -p regia_agent_world --lib net_session`: `prediction` status object on `net.stats`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide.

```json
net.play_feel {}
```

## Sustained motion (ADR-17233)

Run `cargo test -p regia_net --test soak_jank -- --nocapture` for the short
clean and lossy check. For all five 120-second profiles add `--ignored` after
`--`. Each `SOAK ` line carries a JSON object for one profile. Deserialize
the object as `regia_net::play_feel::SoakReport` and insert it as a resource
on the host world to inspect that window through `net.play_feel {}`. The
`soak_report` field is null until a host publishes one. Reading a report
neither starts a simulation nor clears counters.

Four clients drive at 60 Hz. `visible_snaps` counts displayed steps over
0.25 m across all four views. `own_snaps` counts the local subset.
`snaps_per_s` and `corrections_per_s` use client-seconds. Compare
`max_step_m` with `correction_p95_m` and `correction_max_m` to distinguish
a displayed jump from a correction absorbed by smoothing. `latency_p95_ms`
and `latency_max_ms` time a steering edge to its first displayed response.
`underruns` counts a client frame once even when several proxies extrapolate
or starve. `extrapolation_ms_per_client` includes both conditions.
`delay_ms` is the mean actual interpolation delay. `up_kbps` and
`down_kbps` are packet body rates in client creation order.

`resim_ticks` counts re-run ticks and `resim_depth_max` measures the longest
correction in ticks. `resim_tick_p99_ms`, `resim_tick_max_ms` and
`rollback_max_ms` are wall times for one re-run tick or the entire rollback.
Use those as profiling data. The CI assertions use only simulated time and
counts.

To inspect a captured window in a headless host, take the JSON following
`SOAK ` on the chosen profile's output line. Publish it in the same world
that answers the agent call.

<!-- ignore-reason: the host supplies the world and a captured JSON record -->
```rust,ignore
let window = serde_json::from_str::<regia_net::play_feel::SoakReport>(record)?;
world.insert_resource(window);
```

After reading `soak_report`, a host can replace the resource with the next
profile or call `world.remove_resource::<regia_net::play_feel::SoakReport>()`
to return to live counters alone.

To diagnose stalls, compare `underruns`, `dilated_frames`, `hitches_detected`,
and `delay_ms` with `net.interpolation` on a client. Live `net.play_feel` also
exposes `interp_dilated_frames` and `interp_hitches_detected`. A catch-up batch
can leave `loss_gap_ms` at zero even though the proxies nearly ran out of
states. After two overrun episodes within 20 s, adaptive playback engages
client-local elastic time dilation (ADR-17300) whenever buffer headroom drops
below 1.25 send intervals, easing playback smoothly instead of holding a
standing delay floor, then speeding back up gently once snapshots refill.
Genuine disconnects remain bounded by the 120 ms per-silence stretch cap and
still extrapolate and starve. A fixed interpolation delay disables this
adjustment.
