# Mesh boolean adapter fuzzing

The standalone cargo-fuzz workspace follows the per-crate media fuzz convention.
It exercises the public adapter, including typed refusals, source bounds, closure,
repeatability, analytic box volumes and batch composition. Inputs are bounded to
two 12-triangle solids. Mode 6 mutates one coordinate with arbitrary float bits.

From this directory, on an authorized build-machine host with nightly and cargo-fuzz:

```sh
sha256sum -c SHA256SUMS
cp ../../../Cargo.lock Cargo.lock
cargo +nightly fuzz run adapter seeds/adapter -- -max_len=24 -max_total_time=300
```

Copying the workspace lock first preserves the tested adapter dependency versions;
the standalone fuzz workspace adds its libFuzzer driver to that local lock.

`SHA256SUMS` records the target, shared driver, manifest and seed hashes. The stable
`cargo test -p regia_mesh_bool --test fuzz_smoke` runs those seeds plus 2,000
repeatable mutations through the same driver. Neither runner catches backend
panics; shipping abort behavior is not masked. Minimize any finding and record
its upstream function and input before proposing an upstream fix. No upstream
source is edited here.

The `cutters` target also feeds randomly placed, invertibly sheared dyadic box
cutters through all three booleans, `verify_closed`, volume bounds, source IDs
and repeat output equality. The stable `random_sheared_cutters_stay_closed` test
runs 512 inputs through the same driver without nightly.

```sh
cp ../../../Cargo.lock Cargo.lock
cargo +nightly fuzz run cutters seeds/adapter -- -max_len=24 -max_total_time=300
```
