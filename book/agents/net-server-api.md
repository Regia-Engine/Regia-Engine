# Server sends and live password gates

`NetServer::send` and `NetServer::broadcast` refuse failed game-message encodes before
queuing anything. They return `SendError::Encode(WireError)` with the codec's first error.
`broadcast` returns `Result<usize, SendError>`: `Ok(n)` still counts individual peers
that refused a successfully encoded message. An encode failure counts once per call,
even with no peers. Essential sends and client game-message sends use the same rule.

Read `net.status.endpoints[].totals.encode_errors` to inspect these failures after the
endpoint next publishes. It counts local codec failures, separately from inbound
`malformed` traffic. A failed encode consumes no reliable rate token or send-queue space.

## Replace a running server's password

Call `NetServer::set_password(Some("replacement".into()))`, or use the agent method:

| Method | MCP tool | Permission | Parameters | Result |
|---|---|---|---|---|
| `net.password_set` | `net_password_set` | `play` | `endpoint`: required server label; `password`: required string or null | `{ queued_for, password_required }` |

```json
{"method":"net.password_set","params":{"endpoint":"server","password":"replacement"}}
```

The agent request applies on the server's next `publish`; step the host and read
`net.status.endpoints[].password_required` to observe the gate. A later request for
the same endpoint replaces the pending one. Removing the endpoint discards its pending
request. The method returns no password, salt or verifier; pending passwords are redacted
from bridge debug output. The audit log retains the usual params hash, not the params.

`password: null` opens subsequent admissions. An empty string is still a password gate,
as with `ServerConfig::password`. Every password replacement refreshes the salt, even
when the password is unchanged. A pending join is checked against the current gate; a
proof from an older challenge cannot pass a newly protected gate. Retry with a fresh
challenge after that refusal. Opening the gate accepts pending joins too. Existing peers keep their admission, peer
ids, match state and authenticated session resume rights. New admissions must satisfy the current gate.
The game/wire protocol versions and content formats do not change.

| Error | Meaning |
|---|---|
| `F0002` | Missing endpoint/password, wrong types, empty endpoint, or unknown parameter. |
| `net_no_endpoint` | No endpoint bridge resource is present. |
| `net_unknown_endpoint` | The label is not published. |
| `net_not_server` | The endpoint is a client. |

Regression coverage: `regia_net` integration test `server_send_password`, server salt
unit test, and `regia_agent` test `password_set_dispatches_and_publishes_without_exposing_secrets`.

Authenticated `ResumeCredential` resumes retain live/dormant admission after gate changes.
Fresh/full handshakes still check the current gate. A held-slot return creates a new peer;
an open-admission ticket does not bypass newly enabled protection, including a gate changed
between its resume reply and confirmation.

## Wrong-password backoff

A server endpoint with a password lists `password_backoff` in `net.status`:

| Key | Meaning |
|---|---|
| `policy` | `failures_before_delay`, `initial_delay_ms`, `max_delay_ms`, `forget_after_ms` from `ServerConfig::password_backoff` |
| `sources` | Sources (one IPv4 address or one IPv6 /64) with wrong passwords on record, at most 4096 |
| `waiting` | Sources that must wait before their next attempt is read |
| `failures_total` | Wrong passwords counted since the server started |
| `refused_total` | Attempts refused unanswered because their source was waiting |

```json
{"method":"net.status","params":{}}
```

```json
{"bridge": true, "endpoints": [{"label": "server", "role": "server", "password_required": true,
  "password_backoff": {"policy": {"failures_before_delay": 5, "initial_delay_ms": 1000,
  "max_delay_ms": 60000, "forget_after_ms": 600000}, "sources": 1, "waiting": 1,
  "failures_total": 5, "refused_total": 3}}]}
```

`refused_total` growing while `failures_total` stays put is one source retrying during its wait.
`failures_total` climbing across many `sources` is a spread-out guesser; raise `max_delay_ms` or
change the password. `net.password_set` clears the table: every source starts over against the new
password.

Regression coverage: `regia_net` lib tests `server::backoff_tests` and `password_backoff`.

## Tick skips

After the host's first `NetServer::skip_ticks`, `net.status` lists `tick_timeline` on every endpoint
that has seen one: on a server the timeline number the last skip set, on a client the one it follows.
A client's `input_timing.clock_reanchors` counts the tick syncs that moved its estimate onto a new
timeline at once. The host drives the tick, so skipping is a host call, not an agent method. An
excerpt of a client endpoint after one skip:

```json
{"bridge": true, "endpoints": [{"label": "client", "role": "client", "tick": 1312,
  "tick_timeline": 1, "input_timing": {"lead_ticks": 3, "clock_resyncs": 0, "clock_reanchors": 1}}]}
```

A server whose `tick_timeline` moved while a client's did not is a client that has not read a sync
since the skip, or one built before the timeline byte (it slews instead and never lists the key). A
skip on a plain link that leaves a client more than 10 s of ticks behind is refused by its forward
guard, as any such sync is; the client's `tick_timeline` does not move (release notes, known issues).

Regression coverage: `regia_net` lib tests `server::backoff_tests` (`skip_ticks`, timeline wrap,
`net_status_reports_the_tick_timeline_and_the_reanchors`) and `tick` (`resuming_further_on_drops_late_inputs_from_before_it`);
`regia_agent` lib test `status_shows_the_tick_timeline_after_a_skip`.
