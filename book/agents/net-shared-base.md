# Net shared base (agents)

`regia_net::shared_base` (ADR-16965) lets a server that sends predictive state deltas step **one** public world per send
for every seat, and derives each seat's delta from it with that seat's differences kept as data. The game-developer
page is [One predicted base for every seat](../user-guide/networking-shared-base.md). The game owns the `SharedBase`
value, so the engine cannot find it on its own: the game publishes its stats under a label into the
`NetSharedBaseStats` resource, and agents read them with `net.shared_base_stats`.

## Publishing (the game)

```text
// On the server, once a second is plenty: stats() allocates one row per seat.
if tick.0 % 60 == 0 {
    shared_base.publish_stats(&mut world.resource_mut::<NetSharedBaseStats>(), "state");
}
```

Insert the resource once (`app.init_resource::<NetSharedBaseStats>()`); without the `ecs` feature it is a plain value
your own agent reply can hold. At most 16 labels are kept (`NetSharedBaseStats::MAX_LABELS`): a new label past that is
refused (`publish_stats` returns `false`), an existing one always refreshes; `remove(label)` forgets one. The stats name
every seat's view mask, so publish them on the server only, never on a player's machine.

## `net.shared_base_stats`

Params: `{}` for every published label, or `{ "label": "<label>" }` for one. Read-only, no socket.

```json
{"jsonrpc":"2.0","id":1,"method":"net.shared_base_stats","params":{"label":"state"}}
```

Result: `{ bases: [...] }`, one entry per label, sorted by label. Without the resource, or before the first publish, the
list is empty. Each entry:

| Key | Meaning |
|---|---|
| `label`, `publishes` | The label, and how many times it was published. A count that stops growing means the game stopped publishing. |
| `sends`, `tick`, `base_tick` | Sends so far, the last send's tick, and the frame it was predicted from (`null`: every seat got a full snapshot). |
| `steps_last`, `world_steps`, `steps_per_tick` | World steps the game reported for the last send, in all, and per tick between the first and the last send. |
| `frames` | Sent frames still kept for acknowledgement. |
| `public_ranges`, `private_ranges` | Ranges in the last frame. Private ones are counted over all seats. |
| `unsettled` | Public ranges whose shared value is still a prediction because a send deferred them. |
| `delta_bytes`, `send_us` | The last send's delta bytes over all seats, and the wall-clock time of `SharedBase::send` in microseconds. |
| `seats[]` | One row per seat, by peer id. |
| `seats[].peer`, `view_mask` | The seat's `PeerId` and its 64-bit view mask. |
| `seats[].on_base`, `acked_tick` | Whether the last send used the shared base for it (`false`: a full snapshot), and the newest kept frame it acknowledged. |
| `seats[].overlay_ranges`, `overlay_bytes` | Private ranges it holds at an older value than the last frame's, or not at all, and the bytes stored for them. |
| `seats[].deferred`, `carried` | Ranges the last send deferred for this seat alone, and public ranges it corrected for this seat but not for every seat. |
| `seats[].delta_bytes`, `kept`, `changed`, `inserted`, `dropped` | The last delta: its length and how many ranges of each kind. |
| `seats[].sends`, `full_sends` | Sends encoded for the seat, and how many were full snapshots. |

## Reading them

- `steps_per_tick` should be about 1 whatever the seat count when frames are acknowledged as they are queued on a
  reliable stream. A value near the seat count means the game still steps a world per seat. A value of 2 or more with few
  seats means the shared base is old: find the seat with the oldest `acked_tick`.
- `full_sends` that keeps growing for one seat means it never acknowledges a frame inside `max_lag_ticks`.
- `carried` above zero on most seats at every send means single seats defer public ranges. Defer them for everyone.
- `unsettled` that only grows means the game defers the same ranges again and again. Send
  `SharedBase::unsettled_keys()` first, oldest first.

## Error codes

| Code | When |
|---|---|
| `shared_base_bad_params` | The params have a key other than `label`, or `label` is not a non-empty string. |
| `shared_base_unknown` | No snapshot is published under that label (call with `{}` to list the labels). |

## Checking it

- `cargo test -p regia_net --no-default-features --lib shared_base`: every seat's bytes equal those of a base of its own
  over random visibility changes, deferrals, losses and rejoins, and the privacy test compares two servers that differ
  only in what is hidden from the watched seat.
- `cargo run --release -p regia_net --no-default-features --example net_shared_base_bench -- 300 8`: world steps per tick
  and delta cost at 8, 20 and 40 seats, against one base per seat. It fails when any seat's bytes differ.
- `cargo test -p regia_agent --lib net_shared_base_stats`: the method, its keys and its error codes.
