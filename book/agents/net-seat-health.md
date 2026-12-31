# Net seat health (agents)

`net.seat_health` (ADR-17190) reports per-seat client health and host-side slow-seat graceful
degradation across both `NetAgentState` endpoints and published `NetExternalStats` replications.
The same `seat_health` object also rides on every peer row returned by `net.peers`.

The method is read-only. It opens no socket and changes no replication state.

## Where the report comes from

- **ECS listen and dedicated servers** (`NetLink` + `ServerBridge` + `ServerReplication`):
  `NetServer::peer_rows` populates transport-level signals (`ack_interval_ms`,
  `ack_interval_max_ms`, `credit_limited_ms`), and `ServerReplication::seat_health` tracks
  per-seat state acknowledgment lag, coalesced sends, and active degradation tier (`0..=3`).
  `net_link_flush` merges both into `NetAgentState`, and `net.seat_health` overlays live
  `ServerReplication` metrics when present in the world.
- **Game-owned external replications** (`ExternalReplication` + `NetExternalStats`): hosts feed
  transport telemetry via `ExternalReplication::update_seat_transport` (using
  `NetServer::seat_transport_sample`) and publish snapshots via
  `ExternalReplication::publish_stats`. Each client row in `ExternalStats` carries `seat_health`.

## Fields

| Field | Meaning |
|---|---|
| `estimated_client_fps` | Client render FPS when reported by the client. Always `null` under the current wire protocol (a client frame-rate wire field is proposed in ADR-17190). |
| `ack_interval_ms` | Smoothed interval between consecutive transport acknowledgments while ack-eliciting packets are in flight, milliseconds. |
| `ack_interval_max_ms` | Longest transport acknowledgment interval in the recent quality window, milliseconds. |
| `credit_limited_ms` | Cumulative time a reliable stream to this peer waited on peer `MAX_STREAM_DATA` flow-control credit, milliseconds. |
| `state_ack_lag_ticks` | Current state-channel acknowledgment lag in server ticks (`server_tick - acked_tick`). |
| `max_state_ack_lag_ticks` | Peak state-channel acknowledgment lag observed for this seat, server ticks. |
| `coalesced_states` | State sends skipped and merged into a wider per-seat coalescing window for this seat. |
| `degradation_tier` | Active host-side degradation tier (`0` = normal, `1` = mild, `2` = moderate, `3` = severe). |
| `send_interval_scale` | Per-seat state send cadence multiplier (`1` = host send cadence, `2..=4` = wider coalescing window). |
| `detail_scale` | Per-seat non-owned detail and byte-budget multiplier (`1.0` = full, `< 1.0` = reduced). Owned entities keep full priority. |

## Calling `net.seat_health`

Optional parameters: `endpoint` (string: endpoint label or external replication label) and `peer`
(integer in `0..=4294967295`). Passing `{}` or `null` lists every published endpoint and external
replication; `endpoint` and `peer` may be passed together.

```text
net.seat_health {}
net.seat_health { "endpoint": "server" }
net.seat_health { "peer": 2 }
net.seat_health { "endpoint": "server", "peer": 2 }
```

```json
{
  "endpoint": "server",
  "peer": 2
}
```

Example response:

<!-- not-a-request -->
```json
{
  "endpoints": [
    {
      "label": "server",
      "role": "server",
      "seats": [
        {
          "peer": 2,
          "name": "remote",
          "rtt_ms": 112.0,
          "estimated_client_fps": null,
          "ack_interval_ms": 24.5,
          "ack_interval_max_ms": 48,
          "credit_limited_ms": 0,
          "state_ack_lag_ticks": 8,
          "max_state_ack_lag_ticks": 11,
          "coalesced_states": 0,
          "degradation_tier": 0,
          "send_interval_scale": 1,
          "detail_scale": 1.0
        }
      ]
    }
  ],
  "replications": [
    {
      "label": "world",
      "tick": 120,
      "seats": [
        {
          "peer": 2,
          "rate": 49152,
          "estimated_client_fps": null,
          "ack_interval_ms": 145.0,
          "ack_interval_max_ms": 210,
          "credit_limited_ms": 120,
          "state_ack_lag_ticks": 26,
          "max_state_ack_lag_ticks": 32,
          "coalesced_states": 18,
          "degradation_tier": 2,
          "send_interval_scale": 3,
          "detail_scale": 0.5
        }
      ]
    }
  ]
}
```

## Errors

| Code | When |
|---|---|
| `seat_health_bad_params` | An unknown parameter key was passed, `endpoint` is not a non-empty string, or `peer` is not a whole integer. Non-object params and out-of-range numeric `peer` values outside `0..=4294967295` return `F0002`. |
| `seat_health_unknown_endpoint` | `endpoint` does not match any published `NetAgentState` report or `NetExternalStats` label. |
| `seat_health_unknown_peer` | `peer` does not match any seat in the selected endpoints or replications. |

## Checking it

- `cargo test -p regia_net --lib slow_seat`: healthy high-RTT seats stay at tier 0; slow seats step through degradation tiers, coalesce sends, and recover with hysteresis; `SlowSeatPolicy::off()` still records health metrics.
- `cargo test -p regia_net --test slow_client -- --nocapture`: slow and uneven-FPS clients (60, 30, 20, 10 fps, uneven frame spikes, LAN control) with frame-independent I/O pumping, wall-clock background pump, host-side slow-seat degradation against frame-coupled clients, and `ExternalReplication` seat degradation.
- `cargo test -p regia_agent_world --lib net_seat_health`: idle world, endpoint + external replication reporting, filters, and all error codes.
