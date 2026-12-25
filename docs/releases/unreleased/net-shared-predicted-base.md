# One shared predicted base for every seat

A server that sends predictive state deltas can step one public world per send for any number of players, instead of one
world per player.

## New

- **`regia_net::shared_base`** (ADR-16965): `SharedBase` (server) and `SharedBaseMirror` (client), with
  `SharedBaseConfig`, `SharedTarget`, `SharedStep`, `SharedPrediction`, `SharedPacket`, `SeatDelta`, `SharedBaseError`,
  `SharedBaseStats` and `SharedSeatStats`. The game steps the shared public state once. Regia keeps each seat's
  visibility and deferred ranges as data and derives its delta. A seat never receives anything about a range hidden from
  it. Guide: `book/user-guide/networking-shared-base.md`.
- **`net.shared_base_stats`** (`net_shared_base_stats`): world steps per tick, delta bytes, and each seat's view mask,
  overlay size and last delta, as published through `NetSharedBaseStats`. Error codes `shared_base_bad_params` and
  `shared_base_unknown`. Agent page: `book/agents/net-shared-base.md`.
- **`net_shared_base_bench`**: a `regia_net` example that compares one base per seat with the shared base at 8, 20 and
  40 seats.

## Changed

- Nothing in existing behavior. `RangeDeltaBatch`, `RangeDeltaEncoder` and the `range-delta` version 1 bytes are the same.

## Fixed

- None.

## Upgrade

- Opt-in. "Moving from one base per seat" in the guide lists the steps. A game that adopts it changes its own state
  message, so it raises its own protocol version.

## Known issues

- A public range that only one seat defers is sent again to the other seats until one send reaches all of them. Defer
  public ranges for every seat with `SharedBase::defer_all`.
