# Net real-process soak on three OS pairs (plan § 2.4, ADR-11221)

This is the v0.9 proof row: one `lockstep_bot` host process and 8 `lockstep_bot` seat processes over real UDP. The
host runs on Linux (the test machine). The seats run on the OS that names the pair. Each pair plays a fixed 36,000
ticks: 10 minutes at the lockstep default of 60 Hz, with the `bots` input mix, a hash checkpoint every 30 ticks,
and the strict majority vote without self-check. `net_pair_soak judge` reads every process's output and exit code
and gives the two counters. The bar for both is 0 (`book/agents/net-soak.md` § Pair soak).

Columns:

- **Crashes** and **Divergences** are the judge's counters.
- **Checkpoints** shows agreed checkpoints and the judge's minimum (every checkpoint but the last 2).
- **Lost / repaired** shows frame datagrams the seats' sequences show lost on the real link, and frames that
  redundancy repaired, summed over the seats.
- **Wire** is the host's lockstep send rate, IP and UDP headers included.
- **Drain** is the host ticks between the match end and the last seat's goodbye.

Wall time is recorded, never a bar.

| Pair | Host | Seats on | Build | Ticks | Crashes | Divergences | Checkpoints (min) | Lost / repaired | Wire kbit/s | Drain ticks | Wall s | Verdict |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| linux-linux | the test machine, Linux 7.3 x86_64 | the same machine (8 processes, UDP to its own address via `0.0.0.0`) | `ba6b0e5` dev | 36,000 / 36,000 | 0 | 0 | 1,200 (1,198) | 0 / 24 | 182 | 1 | 600.2 | PASS |
| linux-windows | the test machine | Windows a test machine, Windows 11 Pro 10.0.26300 x86_64 (8 processes, `x86_64-pc-windows-gnu` build) | `ba6b0e5` dev | 36,000 / 36,000 | 0 | 0 | 1,200 (1,198) | 0 / 16 | 179 | 8 | 613.4 | PASS |
| linux-macos | the test machine | MacBook, Apple M5, macOS 26.6 (8 processes, native `aarch64-apple-darwin` build) | `ba6b0e5` dev | 36,000 / 36,000 | 0 | 0 | 1,200 (1,198) | 0 / 0 | 182 | 0 | 600.3 | PASS |

Run 2026-11-27. The host printed `verdict PASS`, `desyncs=0` and `done 36000`. Every seat printed `seat` with
`ticks: 36000` and exited 0. The host's soak line:

```text
soak {"ticks_target":36000,"ticks":36000,"match_end_tick":35999,"seats":8,"joined":8,"finished":[0,1,2,3,4,5,6,7],"lost":[],"unfinished":[],"divergences":0,"resyncs":0,"checkpoints_agreed":1200,"hash_every":30,"drain_ticks":1,"deadline":false,"wire_bps":182271,"elapsed_ms":600217}
```

Linux-Windows, run 2026-11-27. The seats crossed the LAN from the Windows machine to the test machine. Every seat
exited 0 after 36,000 frames. The host's wall time includes about 13 s of waiting for the seats to join while the
runner copied the seat binary. The host's soak line:

```text
soak {"ticks_target":36000,"ticks":36000,"match_end_tick":35999,"seats":8,"joined":8,"finished":[0,1,2,3,4,5,6,7],"lost":[],"unfinished":[],"divergences":0,"resyncs":0,"checkpoints_agreed":1200,"hash_every":30,"drain_ticks":8,"deadline":false,"wire_bps":178536,"elapsed_ms":613392}
```

Linux-macOS, run 2026-11-27. The seats crossed the LAN from the Mac to the test machine. Every seat exited 0 after
36,000 frames. The host's soak line:

```text
soak {"ticks_target":36000,"ticks":36000,"match_end_tick":35999,"seats":8,"joined":8,"finished":[0,1,2,3,4,5,6,7],"lost":[],"unfinished":[],"divergences":0,"resyncs":0,"checkpoints_agreed":1200,"hash_every":30,"drain_ticks":0,"deadline":false,"wire_bps":182275,"elapsed_ms":600332}
```

A first Linux-Windows attempt was discarded because of a runner bug: its seat processes never started, because
`powershell -Command -` reads stdin line by line. The judge counted it as 9 crashes, which was the correct verdict
for that attempt. A 2-seat, 600-tick smoke then passed, and the full run above followed.

## Reproduce

Build `lockstep_bot` and `net_pair_soak` (`cargo build -p regia_net_soak --bins`). For a seat machine of another
OS, build `lockstep_bot` for that target. Then follow the recipe in `book/agents/net-soak.md` § Pair soak. The
host was:

```text
lockstep_bot host --bind 0.0.0.0 --port <port> --seats 8 --ticks 36000
```

and each seat:

```text
lockstep_bot seat --bind 0.0.0.0 --server <host>:<port> --seat <i> --ticks 36000 --mix bots
```

## Limits

- The Linux-Linux row ran on one machine. The datagrams are real UDP between separate processes, but they never
  leave the host. A run across two Linux machines (the test machine and another Linux host) is owed.
- The pairs ran on the office LAN, with no impairment. The impaired-link coverage is the in-process soak
  (`cargo xtask net-soak`).
