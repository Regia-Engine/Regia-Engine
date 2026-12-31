# Test a silent listen-host loss

Use a development session with debug assertions enabled, one listen host, and four
clients. Use an encrypted connection and enable migration on every machine. Connect
the agent to each process independently. A command sent to a client cannot stop
another process.

1. Send `net.migration` with `{}` to list the local labels. On the listen host,
   wait for the first successor to be warm. Check that all clients show the same
   `handoff.epoch`, `roster_version` and ordered `successors`. On that successor,
   check `promotable` and `handoff.granted`. Record its tick and all entity ids.
2. Play longer than 60 seconds. To reproduce a late takeover quickly in a harness,
   use a manual link clock starting at 180,000 ms. Keep stepping normally.
3. On the host, send the request below with the exact label. Keep sending numbered
   commands from each survivor while the match changes hands.

```json
{"jsonrpc":"2.0","id":1,"method":"net.force_host_loss","params":{"endpoint":"server"}}
```

`net.force_host_loss` (tool `net_force_host_loss`) requires the `play` permission.
It returns `{"endpoint":"server","queued":false}` when it stops an active
`NetLink` in listen-server mode. This drops the transport without a goodbye.
The next flush removes its report. The app process stays alive.

For a standalone server publishing `HandoffHost` or a promoted `HandoffClient`,
`queued:true` means the game must consume `NetAgentState::take_host_loss(label)`
before the next receive and drop its server. Until then `net.migration` shows
`host_loss_pending:true`. Repeated requests coalesce. Removing the handoff report
or changing generation cancels a pending request.

## Verify recovery

Poll `net.migration` on the surviving processes with their own labels. The tool is
`net_migration` and requires `read`. Each `endpoints` entry contains the journal's
`tick`, `base_tick`, `promotable`, `refused` and `last_refusal`. The nested
`handoff` object reports `host_losses`, `host_lost_ms`, `takeover_ms`, `state`,
`role`, `expected_peers`, `resumed_peers`, `quorum` and `last_handoff_ms`.
A null `handoff` means the game has published no election state.

For a deterministic four-client harness, run the first check on the original
server before the drop and the remaining checks on its first warm successor
after the drop. Substitute each local label.

```text
wait_until net.migration {"endpoint":"server"}: endpoints[0].successors[0].state == "warm"
wait_until net.migration {"endpoint":"client1"}: endpoints[0].handoff.role == "promoted"
expect net.migration {"endpoint":"client1"}: endpoints[0].handoff.quorum == true
wait_until net.migration {"endpoint":"client1"}: endpoints[0].handoff.resumed_peers == 3
expect net.migration {"endpoint":"client1"}: endpoints[0].handoff.host_losses == 1
```

- Expect `host_losses` to advance once. The first successor moves through `armed`
  to role `promoted`. Look for `quorum:true` and three remote resumes among four
  surviving players. The others move through `resuming` to `resumed` under their
  previous ids. A fast transition can fall between polls.
- Count simulated time from the last host step to the first resumed state on
  every survivor. `last_handoff_ms` omits the silence before detection.
- Compare every entity and its fields at the agreed tick. Check that the next
  authority step is exactly one later. Inspect `reliable.lost` and the game's
  applied command numbers. A redelivery is safe when the game applies it once.

## Errors

| Code | Action |
|---|---|
| `host_loss_disabled` | Run a development build with debug assertions. |
| `host_loss_invalid` | Supply one nonempty endpoint string. |
| `host_loss_not_listening` | Select a running listen server or a published standalone handoff host. |
| `migration_unknown_endpoint` | List current reports with `net.migration` and `{}`. |

The dispatcher can reject a missing or mistyped required parameter or a denied
permission before the handler runs.

See [Continuing after a listen host disappears](../user-guide/networking-host-loss.md)
and [NetLink host migration](net-link-migration.md).
