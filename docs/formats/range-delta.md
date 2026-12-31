# Keyed byte-range delta (wire bytes, format version 1)

Owner: `regia_net::range_delta` (ADR-16100). Not a file: the bytes an app sends a recipient so the recipient can turn
the snapshot it holds (the *base*) into the sender's current snapshot (the *target*). A full snapshot is a delta against
no base. The layout is fingerprinted from `regia_net::range_delta::RANGE_DELTA_LAYOUT` (format `range-delta` in
`docs/formats/format-hashes.ron`); a layout change is a new format version.

## Snapshots

A snapshot is an ordered list of keyed byte ranges. A key is `(kind: u32, sub: u64)`, ordered by `kind` and then by `sub`;
keys are strictly increasing, and two ranges match only when their keys are equal. A range is at most `u32::MAX` bytes and
a snapshot's ranges total at most the receiver's cap (`RangeSnapshot::max_bytes`, default 16 MiB,
`DEFAULT_MAX_SNAPSHOT_BYTES`). `RangeSnapshot::push` refuses a key out of order, a range too long and a snapshot over its
cap with a typed `RangeDeltaError`.

## Layout

Integers in the fixed header are little-endian; `varint` is unsigned LEB128 (at most 10 bytes, no overflow past `u64`).

| Field | Encoding | Meaning |
|---|---|---|
| magic | `RGRD` | |
| version | `u32` | 1 |
| flags | `u8` | 0; any other value is refused |
| base fingerprint | `u64` | fingerprint of the base the delta was made against (the empty snapshot's for a full snapshot) |
| target fingerprint | `u64` | fingerprint of the snapshot the delta produces |
| target ranges | varint | range count of the target |
| target bytes | varint | total range bytes of the target |
| ops | | until the end of the bytes |

| Op | Tag | Body | Effect |
|---|---|---|---|
| keep | 1 | `count` varint (> 0) | copy the next `count` base ranges |
| drop | 2 | `count` varint (> 0) | skip the next `count` base ranges |
| insert | 3 | `kind` varint (≤ `u32::MAX`), `sub` varint, `len` varint (≤ `u32::MAX`), bytes | add a range with a new key |
| replace | 4 | `len` varint, bytes | the next base range's key with new bytes |
| patch | 5 | `edits` varint, then per edit `skip`, `delete`, `insert` varints and `insert` bytes | the next base range's key, its bytes edited; the bytes after the last edit are copied |

Keep, drop, replace and patch consume base ranges in order; the ops must consume the whole base. An edit copies `skip`
bytes of the base range, skips `delete` base bytes and writes its `insert` bytes.

## Fingerprints

`range_hash(bytes)` is a 64-bit hash of the bytes (seeded with their length, eight little-endian bytes per step, a
zero-padded tail, a final avalanche). A snapshot's fingerprint folds `(kind, sub, len, range_hash)` for each range in order
and then the range count. The receiver checks the base fingerprint before applying and the target fingerprint after: a
delta made against another base is refused (`BaseMismatch`) and so is one whose result differs from what the sender had
(`TargetMismatch`). The fingerprints catch mistakes, not attacks: authenticate the transport.

## Encoder rules (the sender's choice only)

- Equal keys whose length and hash match, and whose bytes match, are kept; runs of keeps and drops are run-length coded.
- A changed range is **patched** only when both its base and target lengths are at most `patch_max_bytes` (default 256 KiB,
  `DEFAULT_PATCH_MAX_BYTES`) and the patch body is strictly smaller than a replacement (one op byte, the length varint and
  the bytes); otherwise it is **replaced**.
- Equal lengths patch each run of differing bytes, merging runs separated by at most 3 equal bytes (`PATCH_MERGE_GAP`).
  Different lengths patch one edit between the common prefix and the common suffix.

Every edit is explicit in the bytes, so a receiver needs none of the sender's configuration: the same delta applies the same
way on any build that reads version 1.

## Receiver checks

`apply_range_delta` refuses, with a typed error and never a panic: a wrong magic, an unknown version, non-zero flags, a base
fingerprint mismatch, a target over the receiver's cap, a range count larger than the base plus the delta could hold, a zero
or out-of-base run, an insert out of key order, an edit past its range, ops that leave base ranges unconsumed, a cut op,
a count or byte total that disagrees with the header, and a target fingerprint mismatch.

## Coverage

`cargo test -p regia_net --no-default-features --lib range_delta` round-trips random snapshots (patch and replace both
exercised), checks a minimal delta for identical snapshots, refuses every truncation and survives bit flips, pins the range
hash, and checks the batch's bytes against serial encodes for 1, 2, 3, 4 and 8 workers. The fuzz target `net.range_delta`
applies mutated deltas to a fixed base and re-encodes the result; the corpus holds the version 1 fixture
(`crates/regia_agent/tests/fixtures/format-corpus/range-delta/`).

`regia_net::shared_base` (ADR-16965) writes these same version 1 bytes from one predicted base shared by all recipients.
Its tests compare every packet with `RangeDeltaEncoder` over the recipient's own base and target.
