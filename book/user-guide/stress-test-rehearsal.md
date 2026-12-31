# Rehearsing a stress test

Before a public multiplayer test, run it once on your own machines. The load bot starts up to a few hundred
headless `regia_net` clients from one machine. The bots join and leave on a schedule, each over its own simulated
link, and send inputs at the server's tick rate. The headless load server replicates an army of units to them. Both
sides write a summary you can diff between runs: server tick cost, bandwidth per client, join latency, refused
joins, disconnect reasons and memory (ADR-16178).

The tools live in the dev-only crate `regia_net_soak` as two binaries, `net_load_server` and `net_load_bot`, built
on its `load` module. Neither ships in a game, so neither has an agent-protocol method. An agent runs the
commands and reads the JSON summaries ([Net load bot](../agents/net-load-bot.md) lists the exit codes and keys).

## Safety

- The bot sends only to the address you give it. `--target` defaults to `127.0.0.1:7777`.
- Targets are IP addresses (or `localhost`). The bot does no DNS lookups, so a typo cannot turn into someone else's
  host.
- A target that is neither loopback nor a private range (RFC 1918, CGNAT `100.64/10`, link-local, IPv6 ULA) prints
  a warning, which the summary also records. Only point the bot at servers you run.
- The bot refuses unspecified, multicast and broadcast targets and port 0.
- Nothing is uploaded. The summaries are local files.

## Build

```sh
cargo build --release -p regia_net_soak --bin net_load_server --bin net_load_bot
```

Use a release build for real runs. A debug build spends its time in the bots and makes the server look slow.

## Run: direct, on one machine

```sh
# terminal 1: 256-peer cap, 30 Hz, 200 units; stop 3 s after the last bot leaves
target/release/net_load_server --max-peers 256 --duration-s 120 --exit-when-empty-s 3 --summary server.json

# terminal 2: 200 bots ramping in over 20 s, 60 s run, spread over 4 processes
target/release/net_load_bot --bots 200 --schedule ramp --ramp-s 20 --duration-s 60 --procs 4 --summary bots.json
```

The server prints its key on start. Pass it to the bots with `--server-key HEX` to pin it. Without a pinned key the
bots accept any server key.

## Run: through a relay

The server can host a relay in its own process (`--relay local`, on `127.0.0.1:7780`) or register with a relay you
run elsewhere (`--relay IP:PORT`). It writes the join code to `--code-file`, and the bots wait up to 10 s for that
file:

```sh
target/release/net_load_server --relay local --code-file code.txt --exit-when-empty-s 3 --summary server.json
target/release/net_load_bot --relay 127.0.0.1:7780 --code-file code.txt --bots 40 --duration-s 30 --summary bots.json
```

The server registers relay-only: its own address is hidden, so every bot's traffic crosses the relay even on a
LAN where a direct path would work. Each bot takes its own relay allocation, so a hosted relay sizes its
allocation ports and per-host cap to `--max-peers`. A relay you run elsewhere keeps its own caps. Its default is 64 clients per host.

## Schedules, links and inputs

| Flag | Meaning |
|---|---|
| `--schedule burst` | every bot joins at once |
| `--schedule ramp --ramp-s S` | joins spread evenly over `S` seconds (default 5) |
| `--schedule churn --ramp-s S --session-s L --gap-s G` | first joins over `S`, then each bot plays about `L` seconds (75-125 %, fixed by the seed), leaves, waits `G` and rejoins |
| `--loss F --delay-ms MS --jitter-ms MS` | every bot's link: loss fraction and one-way delay and jitter, each way |
| `--input random-walk` / `scripted` | how bots choose inputs (`scripted` needs `input.script` in the TOML) |
| `--procs N` | spread the bots over `N` child processes and merge their summaries |
| `--seed N` | the run seed (schedule, inputs, links, relay keys) |
| `--connect-timeout-ms MS` | give up on a join after `MS` milliseconds (default 10000) |

A TOML file (`--config run.toml`) holds the same settings, plus link groups for bots on worse networks. A flag
overrides the file wherever it appears on the command line:

```toml
target = "127.0.0.1:7777"
bots = 64
duration_s = 60

[schedule]
kind = "churn"
over_ms = 10000
session_ms = 20000
gap_ms = 3000

[link]
loss = 0.01
delay_ms = 40
jitter_ms = 10

[[link.groups]]   # bots 48..64 on a mobile-like link
first = 48
count = 16
loss = 0.05
delay_ms = 120
jitter_ms = 30
```

Unknown keys are errors, so a misspelt setting is never silently ignored. Values are checked before any bot
starts, and a bad one stops the run with a message naming it:

- `loss` (for the link and every group) is a fraction from 0 to 1.
- `--connect-timeout-ms` and a churn `session_ms` must be above zero; the second-valued flags must be finite and not
  negative.
- A ramp or churn whose last bot would join at or after the run's end is refused, rather than leaving bots that
  never join.
- `--ramp-s`, `--session-s` and `--gap-s` are refused for a schedule that does not use them (`burst` uses none,
  `ramp` only `--ramp-s`).
- Scripted `buttons` are 0 to 127.

The server refuses `--tick-hz` outside 1 to 240, `--max-peers` and `--units-per-tick` of 0, and `--units` above
65535, instead of clamping them. Listening on every interface (`--bind 0.0.0.0`) or a public address prints a
warning.

## Reading the summary

Both binaries print a table and write JSON (`--summary`). The JSON fields have stable names: `kind`
(`net_load_server` or `net_load_bot`) and a `version` that changes only when a field changes meaning.

Server (`server.json`):

| Field | What it tells you |
|---|---|
| `tick_ms` (`p50`/`p95`/`p99`/`max`) | wall time of each frame that ran a tick: receive, simulate, broadcast and send. Compare it with `tick_budget_ms` (33.3 at 30 Hz). A p99 near the budget means the server is about to fall behind. |
| `catch_up_frames` | frames that had to run more than one tick. Above zero means the server, or the machine it shares, stalled. |
| `peak_peers`, `joins`, `left_by_reason` | how many players it held and why they left: `left` is a clean goodbye, `timeout` a lost link |
| `rejected_by_kind`, `handshakes_refused` | joins it turned away (`full` and so on) and handshakes dropped before a peer existed |
| `down_bytes_per_s`, `up_bytes_per_s` | bandwidth per peer, from the link layer's byte counts (connection bodies: the per-packet `regia_net` header, the handshake, and the IP and UDP headers are not counted), over the span between the peer's first and last 100 ms sample; peers sampled for under 500 ms are left out |
| `missed_input_ticks` | ticks simulated without a peer's input: inputs arriving late or lost |
| `rss` | the server process's resident and peak memory |
| `relay` | the hosted relay's status: allocations, bytes forwarded, refusals |

Bots (`bots.json`):

| Field | What it tells you |
|---|---|
| `sessions`, `joined`, `refused`, `refused_by_reason` | join attempts, the ones that reached `Connected`, and why the rest failed (`denied:full`, `connect_timeout`, `relay:<code>`) |
| `ends` | how every session ended. `left` and `run_end` are the bot's own goodbyes. `disconnected:<reason>` means the server ended it. |
| `routes` | on a relay run, bots by the route their join path last reported (`relayed`, `direct`, `direct_chosen`) |
| `join_latency_ms` | time from the start of a session to `Connected`, including the relay lookup on a relay run |
| `down_bytes_per_s`, `up_bytes_per_s` | UDP payload per bot while connected |
| `peak_connected`, `inputs`, `messages` | load actually applied; with `--procs`, `peak_connected` is the sum of each process's peak (an upper bound: the server's `peak_peers` is exact) |
| `local_errors` | sessions that could not start on this machine (sockets, bad code). These are not server failures. |
| `never_connected` | bots with no session that reached `Connected`, including bots the schedule never started |
| `processes_failed`, `bots_unreported` | with `--procs`, child processes that failed (spawn error, non-zero exit or an unreadable summary) and the bots they ran. The rest are still merged and written, and the run exits with status 2. |
| `clients` | one row per bot, for finding the outliers |

To compare two runs, diff the JSON files or load them with any JSON tool. Percentiles are nearest-rank, so a value
is always one that was actually measured.

## Limits

- One machine running both the server and the bots measures them together. On a shared machine, the server's
  `tick_ms` includes time stolen by the bot processes. Use `--procs` to spread the bots over cores, or run the bots
  on a second machine.
- A bot is a protocol client, not a game: it runs no prediction or rendering. To load a game's own simulation, run
  that game's server and give the bots its game type and an input generator (the `BotInput` trait in
  `regia_net_soak::load`).
- Per-bot links are simulated by `regia_net`'s client conditioner on the bot side. Server-side impairment is
  `regia_net_soak`'s impairment network ([Net soak](../agents/net-soak.md)).
- A bot that leaves before it sees `Connected` (`*_before_join` in `ends`) may already hold a slot on the
  server. The server keeps that peer until its timeout (`left` shows `timeout`), so with `--exit-when-empty-s`
  a churn run can end later than the bots.

## Reference numbers

Bots and server on one 32-thread Linux machine that other jobs were loading heavily. Loopback, the default
200-unit army at 30 Hz, a 30 s run, release build:

| Run | Joined | Server tick p50 / p99 / max (ms) | Down / up per bot (B/s, p50) | Join p99 (ms) | Server RSS |
|---|---|---|---|---|---|
| 64 bots, ramp 5 s | 64 / 64 | 0.34 / 0.76 / 3.7 | 13 666 / 1 416 | 10 | 10.4 MiB |
| 200 bots, 4 processes, ramp 10 s | 200 / 200 | 1.05 / 12.7 / 24.5 | 13 547 / 1 489 | 9 | 19.3 MiB |
| 200 bots, churn, 2 % loss, 40 ± 10 ms | 636 / 639 sessions | 0.14 / 7.2 / 14.1 | 13 414 / 1 989 | 350 | 15.2 MiB |
| 40 bots through a hosted relay | 40 / 40 | 0.31 / 0.76 / 4.1 | 15 226 / 2 471 | 271 | 8.3 MiB |

The two sides measure differently: a bot counts every UDP payload byte at its own socket (handshake and relay
lookup included) and divides by its connected time, while the server reads `regia_net`'s per-peer link counters
in 100 ms samples, which count connection bodies without the per-packet header. On the small upstream input
packets that header is about a fifth of the bytes, so the server's `bytes_received` reads about 20 % under the bots'
`bytes_out` on a clean link. Compare runs side by side, not one side against the other. A relay run adds the relay
lookup to join latency.
