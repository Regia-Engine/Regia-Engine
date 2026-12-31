# Agent transport limits and the named port

The agent server disconnects a client that stops mid-request, stops reading its replies or stays
silent too long, and it refuses clients over a fixed count (ADR-16022). A slow or silent client
cannot hold the server or lock others out. The same limits apply to the WebSocket listener and to
the [local transport](local-transport.md), each counted on its own.

| Method | Params | Result |
|---|---|---|
| `agent.transport` | none | `{ serving, limits: { handshake_ms, request_read_ms, reply_write_ms, idle_ms, max_connections }, websocket: { open, accepted, refused, idle_closed, request_read_closed, reply_write_closed, url, port, port_named }, local: { …the same counters, address } }` |

- `serving` is `false`, alone, in an app whose agent server did not start (a call made in process).
- A limit of `null` is switched off.
- `open` counts the connections open now, with those still in the handshake. The other counters run
  from the start of the app.
- `port_named` is true when the host, the command line or the environment named the port.
- `local` is `null` where no local transport runs (Android, or a socket that could not be bound).
- The listener an editor opens for a launched tool is not in the result.

## The limits

| Limit | Default | What it covers | What the client sees |
|---|---|---|---|
| `handshake_ms` | 2 s | The whole handshake, however its bytes arrive. | The connection closes; a local client is answered `{"authenticated":false}`. |
| `request_read_ms` | 60 s | One request, from its first byte to its last. A ping inside a half-sent message does not extend it. | WebSocket: close code 1008, reason `request_read_timeout`. Local: an error response without an id, then the close. |
| `reply_write_ms` | 60 s | One reply, from the first byte written to the last. | The connection closes without a word, since the client is not reading. |
| `idle_ms` | 30 min | The time without a request or a WebSocket ping. | WebSocket: close code 1001, reason `idle_timeout`. Local: the connection closes. |
| `max_connections` | 16 | Connections open at once on one listener. | WebSocket: HTTP 503 with `too_many_connections: …` in the body. Local: `{"authenticated":false,"code":"too_many_connections","message":…}`. |

- The time the app takes to answer counts toward none of them: a call that waits ten minutes for a
  bake does not make its connection idle.
- A client that keeps a connection for events it may not need for half an hour sends a WebSocket
  ping, or any call, before `idle_ms` passes. One that finds its connection closed connects again;
  the token stays valid.
- A client over the cap is refused whatever token it presents. The answer tells it the cap and nothing else.
  At most four refusals are answered at once; during a flood the rest are closed without an answer.
- A tool the editor launched keeps one connection for as long as it runs, so its listener has no
  idle limit.
- `regia render --serve` applies the same limits to its HTTP connections
  ([Headless scene render](scene-render.md)). They are not in the `agent.transport` result.

## Naming the port

Without a name the server takes a random free port and prints nothing: read
`<project>/.regia/agent/endpoint.json` ([Connecting](protocol.md#connecting)). To name one:

| Where | How |
|---|---|
| Any app with the agent server | `REGIA_AGENT_PORT=7001` in its environment |
| A dedicated server | `--agent=7001` |
| `regia server` | `--agent=7001`; the server process gets the port, the `--clients` do not |
| A Rust host | insert `regia_agent::transport::AgentTransport { port: Some(7001), .. }` before `AgentPlugin` finishes |

- Port `0` takes any free port and prints it like a named one.
- The `=` is needed. Bare `--agent` starts the server on a random port and prints nothing, and the
  argument after it keeps its own meaning.
- The first match wins: a device dev launch, then the Rust host and `--agent=PORT` (the command line replaces the
  port the host set), then `REGIA_AGENT_PORT`, then a random port.
- A named port that is in use starts no agent server: the app logs `agent server not started` and
  runs on. It never moves to another port. A `REGIA_AGENT_PORT` that is not a port does the same; a
  bad `--agent=` value is a configuration error and the dedicated server exits.
- The listener stays on `127.0.0.1` and needs the token whichever way the port is chosen.
- The editor and the session harness do not pass their own `REGIA_AGENT_PORT` on to the games they
  start. A session role can name one in its own `env`.

### The listening line

An app whose port was named prints one line on stdout when it listens:

```text
regia-agent-listening {"endpoint_file":"/work/game/.regia/agent/endpoint.json","pid":4242,"port":41234,"url":"ws://127.0.0.1:41234"}
```

The prefix `regia-agent-listening ` and these four keys are stable; new keys may be added, in any
order. `endpoint_file` is `null` when the file could not be written. The line is printed after
`endpoint.json` is, with the same `url`, and it never holds the token. Read the token from the
`token` file next to `endpoint_file`.

```sh
REGIA_AGENT_PORT=0 ./my_game | while read -r line; do
  case "$line" in "regia-agent-listening "*) echo "${line#regia-agent-listening }"; break ;; esac
done
```

## From Rust

`AgentTransport { port, limits }` is a resource a host inserts before `AgentPlugin` finishes.
`TransportLimits` holds the five limits, and `Duration::MAX` switches a deadline off.
`server::start_with_limits` and `local::start_with_limits` start one listener under limits of your
own, and the `stats` of the `Server` and `LocalServer` they return give its `ListenerCounts`.

## Errors

| Code | When |
|---|---|
| `too_many_connections` | The listener has `max_connections` open. Close one, or wait, and connect again. |
| `request_read_timeout` | A request was started and not finished within `request_read_ms`. The connection is closed. |
| `idle_timeout` | Nothing arrived for `idle_ms`. The connection is closed; connect again. |
| `reply_write_timeout` | In the log only: the client did not take a reply within `reply_write_ms`. |

`agent.transport` itself takes no parameters and has no error of its own.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`).

```json
agent.transport {}
```
