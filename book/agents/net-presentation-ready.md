# Inspect a delayed match start

Use the server process. For a session, read `session.state {}` and inspect
`presentation`. For a game that publishes its own endpoints, read `net.status {}`
and select the server by `endpoints[].label`. Its `presentation` field appears
once the game enables the gate and calls `NetServer::publish`.

Both reads are observational. Polling them cannot start a match. Neither method
adds a parameter, permission or error code.

```json
{
  "travel_id": 7,
  "elapsed_ms": 3000,
  "timeout_ms": 20000,
  "opened_by": null,
  "seats": [
    {"peer": 1, "local": 0, "ready": true, "legacy": false},
    {"peer": 2, "local": 0, "ready": false, "legacy": false}
  ],
  "late_seats": []
}
```

| Field | Meaning |
|---|---|
| `travel_id` | Level instance. Restart comparisons when it changes. |
| `elapsed_ms`, `timeout_ms` | Server time since activation and the configured limit. Elapsed time freezes when the gate opens. |
| `opened_by` | `null` until the game polls and opens the gate. Then `ready` or `timeout` until travel. |
| `seats` | Live players ordered by peer and local index. A legacy peer has `legacy: true` and counts as ready immediately. |
| `late_seats` | The `{peer, local}` pairs missing at a timeout. This list survives later reports and disconnects. |

1. Read the server's travel id and the seats with `ready: false`. A client in
   `in_game` can still be waiting for an uncovered frame.
2. Advance the game with `play.step` in a stepped run and read the same server
   again. A removed seat must leave the live list. A new seat after opening
   cannot close the gate.
3. When `elapsed_ms` reaches the limit with `opened_by: null`, check whether
   the game's other start conditions have allowed it to poll. A timeout names
   the affected seats even when a report arrived before that poll.
4. For a client on the engine loading screen, inspect `level.status` and
   `render.present_times`. For a custom screen, verify that the client reported
   the id captured at load start after presenting its first clear frame.

See [Start the countdown after players can see the level](../user-guide/presentation-ready.md)
for both client paths.
