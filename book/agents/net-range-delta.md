# Net range deltas (agents)

`regia_net::range_delta` (ADR-16100) is a codec helper for apps that compose their own state packets: describe a
snapshot as an ordered list of keyed byte ranges, and the module encodes, for every recipient at once, the delta from the
snapshot that recipient holds to the one it should hold. It is generic: the keys and bytes are the app's, and nothing in it
knows about entities or components. The wire bytes are the frozen format `range-delta`
(`docs/formats/range-delta.md`).

It has no protocol method of its own: the deltas are app payload, sent on whatever channel the app already uses
(`NetLink` messages, a session's game channel). Agents see them as bytes in `net.bandwidth` and the bench below.

## Snapshots and views

- `RangeKey::new(kind, sub)`: keys order by `kind`, then by `sub`, and must be strictly increasing within a snapshot.
- `RangeSnapshot::push(key, bytes)` appends a range, hashing it once; it refuses a key out of order, a range over
  `u32::MAX` bytes or a snapshot over its cap (`with_max_bytes`, default 16 MiB) with a `RangeDeltaError`, never a panic.
- Build the **canonical** snapshot once per send. A recipient that sees exactly it takes `DeltaTarget::Shared`. A
  recipient that sees a different view gets a `RangeView` holding only the differences: `set(key, bytes)` adds or
  overrides a range, `hide(key)` removes one. The encoder walks the canonical snapshot and the view together and never
  builds the merged target.
- `RangeSnapshot::assign_target(&shared, target)` materializes a target, for the app's own record of what a recipient
  holds once it acknowledges.

## Encoding

<!-- ignore-reason: `clients`, `shared` and `client.send` are the app's own recipient records, snapshot and transport -->
```rust,ignore
use regia_net::range_delta::{DeltaTarget, RangeDeltaBatch, RangeDeltaConfig, RecipientDelta};

let mut batch = RangeDeltaBatch::new(RangeDeltaConfig::default());
batch.set_workers(8); // 0 = the compute pool's thread count, 1 = serial on the calling thread
// once per send:
let recipients: Vec<RecipientDelta<'_>> = clients
    .iter()
    .map(|c| RecipientDelta { base: c.acked.as_ref(), target: c.view.map_or(DeltaTarget::Shared, DeltaTarget::View) })
    .collect();
batch.run(&shared, &recipients);
for (i, client) in clients.iter().enumerate() {
    if let (Some(Ok(_stats)), Some(bytes)) = (batch.result(i), batch.delta(i)) {
        client.send(bytes);
    }
}
```

- Each recipient is one job on the `regia_core::tasks` compute pool; results come back by recipient index. The bytes are
  identical for every worker count, serial included, and on every platform (no hash-map order, no float).
- The batch keeps each recipient's encoder and output buffer between calls, so a steady send allocates nothing once the
  buffers have grown. `last_timings()` reports the batch's elapsed time and its jobs' summed time.
- A base of `None` is a full snapshot (for a joining recipient or one whose acknowledgement is too old).
- `encode_range_delta` is the one-off form; `RangeDeltaEncoder` is the reusable single-recipient form.

## Applying

`apply_range_delta(base, &bytes, &mut out)` rebuilds the target into `out` (reusing its buffers). It refuses a delta made
against another base (`BaseMismatch`), one whose result differs from what the sender had (`TargetMismatch`), a target over
`out`'s cap and any malformed byte, each as a typed error. A receiver needs none of the sender's configuration.

## Patch or replace

A changed range is patched when both lengths are at most `RangeDeltaConfig::patch_max_bytes` (default 256 KiB) and the
patch is strictly smaller than sending the range again; otherwise it is replaced. The rule only affects size: the edits are
explicit in the bytes.

## Checking it

- `cargo test -p regia_net --no-default-features --lib range_delta`: random round trips, minimal deltas for identical
  snapshots, refusals, and batch bytes equal to serial encodes for 1, 2, 3, 4 and 8 workers.
- `cargo run --release -p regia_net --no-default-features --example net_range_delta_bench -- 200 8`: an army-sized match
  (14 recipients, 200 units, two side views, lagged acknowledgements, one rejoin per send); prints the batch time per send
  and per sim tick, bytes per recipient and allocations per send. Pass `1` workers for the serial reference.
  Each recipient's job is about 12 µs at 200 units and 24 µs at 400, so waking pool threads costs about as much as
  it saves: compare `1` and `8` on the target host before choosing. The bytes are the same either way.
- The fuzz target `net.range_delta` applies mutated deltas to a fixed base and re-encodes what applies
  (`cargo test -p regia_agent --test fuzz_targets`).
