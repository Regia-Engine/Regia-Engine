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
