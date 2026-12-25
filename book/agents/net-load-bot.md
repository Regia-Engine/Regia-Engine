# Net load bot

`net_load_bot` and `net_load_server` rehearse a multiplayer stress test: up to a few hundred headless `regia_net`
clients against a headless server that replicates an army of units (ADR-16178). They live in the dev-only crate
`regia_net_soak` and never ship in a game, so they have no agent-protocol method. An agent runs the two commands,
checks the exit status and reads the JSON summaries. [Rehearsing a stress test](../user-guide/stress-test-rehearsal.md)
covers the flags, the TOML config and what each number means.

## Run it

```sh
cargo build --release -p regia_net_soak --bin net_load_server --bin net_load_bot
target/release/net_load_server --duration-s 90 --exit-when-empty-s 3 --summary server.json &
target/release/net_load_bot --bots 200 --schedule ramp --ramp-s 10 --duration-s 60 --procs 4 --summary bots.json
wait
```

Run the server first and wait for its key line before starting the bots, or give the bots `--server-key HEX`.
`--help` on either binary prints every flag.

## Exit status

| Status | Meaning |
|---|---|
| 0 | the run finished and the summary was written |
| 2 | bad flags or config, a socket or file error, or (with `--procs`) a child process that failed |

Every error goes to stderr as one line, `net_load_bot: <message>` or `net_load_server: <message>`, naming the
flag or config key at fault: `link.loss = 1.5: a loss fraction must be in 0..=1`, `--gap-s does not apply to the ramp schedule`, `--tick-hz: 0 is
outside 1..=240`. A bad config never starts a bot.

When some `--procs` children fail, the bot still merges the ones that finished, prints the table and writes the
summary, then exits 2 with `<n> of <total> bot processes failed (<b> bots unreported): <reasons>`. Read the summary's
`processes_failed` and `bots_unreported` before trusting its totals. When every child fails, nothing is written.

A run whose joins were all refused still exits 0: refusals are a result, not an error. Check the summary.

## What to check in the summaries

Both files carry `kind` (`net_load_bot` or `net_load_server`) and `version` (1). Keys only get added within a
version, so a reader of version 1 keeps working.

Bots (`bots.json`):

- `joined` against `sessions`, and `refused_by_reason` for why joins failed.
- `never_connected`: bots that never reached `Connected`. Above zero on a run that should have filled the server
  means some players would never have got in.
- `processes_failed` and `bots_unreported`: zero unless a `--procs` child failed.
- `ends`: `disconnected:<reason>` entries are sessions the server ended.
- `join_latency_ms.p99`, and `clients` (one row per bot) to find the outliers.

Server (`server.json`):

- `tick_ms.p99` against `tick_budget_ms`, and `catch_up_frames`.
- `peak_peers` (exact, where the bots' `peak_connected` with `--procs` is an upper bound).
- `left_by_reason`: a `timeout` count above the bots' own disconnects means links were lost.
- `missed_input_ticks`, `down_bytes_per_s`, `up_bytes_per_s`, `rss`.

Percentiles are nearest-rank, and the multi-process merge recomputes them from every bot's raw samples, so each value
is one that was measured.

## Safety

The bot sends only to the literal IP address it is given (`127.0.0.1:7777` by default) and warns when that address
is public. The server warns when it listens on every interface or a public address. Only load servers you run.
