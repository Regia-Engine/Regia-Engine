# Relay capacity and sizing

<!-- index: Relay capacity -->
<!-- index: Relay sizing -->

How many matches and clients one relay process carries, how it was measured, and how to size a
relay deployment. The relay itself (join codes, allocations, caps) is
[Relay status (agents)](../agents/net-relay.md); the design is spec 120 § 10.6 and ADR-16175.

## How the relay spends its time

One relay process is one thread with no locks. Each `RelayServer::update` reads the control
socket and every allocation port that has traffic, routes each datagram through a table lookup
(O(1) per datagram), and forwards it. A forward copies nothing and allocates nothing: the relay
receives a batch into one reused buffer and sends the forwards straight from it. On Linux and
Android:

- receives use `recvmmsg` and sends use `sendmmsg`, up to 64 datagrams per system call per port;
- a bound relay keeps its sockets in one `epoll` set, reads only the ports that are ready, and
  `RelayServer::wait` blocks until a datagram arrives, so a datagram is forwarded on arrival.

On Windows, macOS and iOS the relay reads every port that holds an allocation on each update and
sends one datagram per call. The forward path is the same and still allocates nothing.

A relayed datagram's cost is mostly the kernel's: one receive and one send through the UDP stack.
The relay's own routing is a few hundred nanoseconds.

## The bench

`crates/regia_net/tests/relay_capacity.rs` holds two `#[ignore]` benches and the correctness tests
that run in CI:

```text
cargo test -p regia_net --test relay_capacity -- --ignored --nocapture --test-threads 1
```

- **Core bench** (`relay_capacity_core_bench`): the relay's routing with no sockets. 4, 8 and 16
  matches of 8, 16, 32 and 40 clients each.
- **UDP bench** (`relay_capacity_udp_bench`, Linux): a real `RelayServer::bind` on loopback. Each
  client and host has its own address in 127.0.0.0/8. The relay thread is pinned to one CPU
  (`RELAY_BENCH_CPU`, default 2) and the traffic generator runs on the other CPUs. Each row runs
  `RELAY_BENCH_SECS` (default 3) seconds after a 0.5 s warm-up. Three loop styles:
  - `Hub`: update, then sleep 2 ms (the lobby hub's loop before ADR-16175);
  - `Wait`: update, then `RelayServer::wait(2)` (the lobby hub's loop now);
  - `Spin`: update in a tight loop (the most the core can forward).

  `RELAY_BENCH_SPIN_ONLY=1` runs only the `Spin` rows.

Traffic is synthetic at army-scale replication rates. The host sends each client two 1,100-byte
datagrams per 30 Hz tick (528 kbit/s down per client), and each client sends 400 bytes at 60 Hz
(192 kbit/s up). One match of 40 clients is 4,800 datagrams/s and 28.8 Mbit/s through the relay.
The `rate` column multiplies those rates to find where the relay saturates.

Latency is the time from the sender's `send_to` to the receiver's read, which includes loopback
and the generator's own scheduling. It is an upper bound on what the relay adds.

## Measured

Hosts: AMD Ryzen 9 7950X3D and Ryzen 9 9950X3D (16 cores, 32 threads each), Linux. Both are shared
build hosts that ran other work at load average 25 to 60 during the benches, so treat every number as
a floor, and the saturation rows as noisy. Dev profile with `regia_net` at opt-level 3:

```text
cargo test --config "profile.dev.package.regia_net.opt-level=3" -p regia_net \
  --test relay_capacity -- --ignored --nocapture --test-threads 1
```

"Before" is the relay before ADR-16175 (two heap allocations per forward, one `recv_from` per
port per update, one `send_to` per datagram, a 2 ms sleep in the hub loop). "After" is this
release.

**Routing only (core bench), 16 matches of 40 clients (640 allocations, 78,788 datagrams/s):**

| | ns/datagram | allocations/datagram |
|---|---|---|
| before (9950X3D) | 212 | 2.00 |
| after (7950X3D) | 46 | 0.00 |

Every match and client count from 4 × 8 to 16 × 40 routes in 40 to 54 ns per datagram after and 170
to 890 ns before. Routing time does not grow with the number of allocations.

**Through real sockets (UDP bench, 7950X3D), relay pinned to one core, 1x rates:**

| loop | matches × clients | datagrams/s | relay CPU % | p50 µs | p99 µs | p99.9 µs |
|---|---|---|---|---|---|---|
| Hub (2 ms sleep) | 4 × 40 | 19,197 | 8.8 | 1,430 | 2,800 | 3,700 |
| Hub (2 ms sleep) | 16 × 40 | 76,737 | 33.4 | 2,770 | 5,190 | 6,910 |
| Wait | 4 × 8 | 3,847 | 2.7 | 70 | 170 | 430 |
| Wait | 4 × 40 | 19,222 | 11.6 | 310 | 1,010 | 2,920 |
| Wait | 16 × 40 | 76,803 | 36.4 | 340 | 900 | 2,260 |
| Spin | 16 × 40 | 76,809 | 90.7 | 310 | 600 | 760 |

The `Wait` loop the lobby hub now runs forwards on arrival. At 16 matches of 40 clients its median
latency is about an eighth of the old 2 ms sleep loop's (340 µs against 2,770 µs), with the same CPU.
Relay CPU at 16 × 40 is about a third of one core.

**Saturation (`Spin`, 16 × 40, rates multiplied):**

| rate | offered/s | delivered/s (after, 7950X3D) | delivered/s (before, 9950X3D) |
|---|---|---|---|
| 2x | 153,636 | 153,609 | 153,644 |
| 4x | 307,216 | 255,498 | 281,474 |
| 8x | 614,535 | 159,030 | 318,410 |

One relay core forwards 250,000 to 320,000 datagrams/s (1.5 to 1.9 Gbit/s of game payload) before
it falls behind. Past that point it delivers less, not more, as the kernel drops datagrams from full
receive buffers. At saturation each forwarded datagram costs 2.1 to 2.7 µs of relay-thread CPU time,
almost all of it in the kernel's receive and send paths. The relay thread got only 60 to 80 % of its
core on these shared hosts, so a dedicated core goes further.

The before and after rows above come from two different hosts. A paired run on one host (9950X3D,
before and after interleaved, relay on one pinned core) is in `docs/perf-log.md`. With the same 2 ms
sleep loop at 16 × 40, relay CPU per forwarded datagram fell from about 3.3 µs to 2.1 µs, and the
relay delivered 86 to 96 % of a 4x offer, where before it delivered 37 to 68 %.

## Sizing

At the bench's traffic, one 40-client match is 4,800 datagrams/s and 28.8 Mbit/s in each direction.

- **CPU.** Plan for half the saturation point, about 125,000 datagrams/s per relay process. That is
  about 26 matches of 40 clients (1,040 clients), or 100 matches of 8, per core. One relay process
  uses one core. On a many-core host, run one relay process per core, each with its own control port
  and `allocation_port_base` range.
- **Network.** At that load a relay sends and receives about 750 Mbit/s of payload plus about 5 % for
  UDP/IP headers. A 1 Gbit/s link fills before the core does, so size by bandwidth on 1 GbE hosts:
  about 30 matches of 40 per link, and less with other traffic.
- **Ports and memory.** Each client holds one allocation port for the match. The pool size
  (`allocation_ports`) caps the clients one process can hold. Per-allocation state measured 540 to
  740 bytes (core bench), and the receive buffer is a fixed 128 KiB per process, so memory is not
  the limit.
- **Latency.** Run the relay loop with `RelayServer::wait` (the lobby hub does). A fixed sleep
  adds up to the sleep length to every datagram.
