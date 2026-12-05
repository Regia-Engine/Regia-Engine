# Content tools performance

This page shows how the content tools behave as content grows: glTF lint, closure assignment,
terrain import, package hygiene, peer logs and the source-lint cache. The scale proof (CT-32,
ADR-8684) runs each tool on generated inputs at three sizes. It keeps two kinds of numbers apart:

- **Work counters** are the same on every run with the same input: candidate pairs, closure
  expansions, retained samples, queued log records, decodes, cache hits and charged bytes.
  `cargo test -p regia_asset_pipeline --test content_scale_counters` asserts them. A regression
  to all-pairs geometry work, a walk that visits an asset twice, a second copy of the terrain
  samples or an unbounded log queue fails that test, whatever the machine.
- **Measurements** are benchmark output only: elapsed time per repetition, allocations and peak
  RSS. No test fails on time.

A row that crosses a configured limit is reported `incomplete` (or `failed` with the tool's own
code). It is never reported complete.

## Run it

```text
# Every workload at tier 0 on this machine (release build), report to n150.json:
cargo run --release -p regia_cli --example content_scale -- --device n150 --tier 0 --out n150.json

# One workload and size, with more repetitions:
cargo run --release -p regia_cli --example content_scale -- --device deck --workload closure --size 100000 --repeat 11 --out deck.json

# All three tiers (the 8 GiB package stream uses a sparse file; see below):
cargo run --release -p regia_cli --example content_scale -- --device dev --tier all --out all.json

# A limit makes a row incomplete instead of complete:
cargo run --release -p regia_cli --example content_scale -- --workload geometry --size 100000 --max-work 1000

# Android: the runtime halves (terrain, logs) as test binaries on the test Pixel 9 Pro:
cargo ndk -t arm64-v8a test --release -p regia_terrain --test content_scale_runtime --no-run
cargo ndk -t arm64-v8a test --release -p regia_core --test content_scale_runtime --no-run
adb -s TESTPHONE0001H push <binary> /data/local/tmp/
adb -s TESTPHONE0001H shell /data/local/tmp/<binary> --ignored --nocapture > pixel-bench.txt
cargo run --release -p regia_cli --example content_scale -- --device pixel9pro --rows pixel-bench.txt --out pixel.json

# One report and matrix from every device:
cargo run --release -p regia_cli --example content_scale -- --merge n150.json deck.json pixel.json --out matrix.json

# Small sample projects (mesh, terrain, package closure, two-peer logs):
cargo run --release -p regia_cli --example content_scale -- --write-samples content-scale-samples
```

The sample prints one line per row (status, p50/p90, the work counter, charged bytes,
allocations, peak RSS) and then the matrix. It exits with status 3 if any measured row is not
complete. In the editor, the agent methods `asset.content_scale_*` run the same plans; see
[Content scale proof (agents)](../agents/content-scale.md).

### Notes on the workloads

- **Geometry** lints one mesh of separate triangles on a 1 m grid in robust mode. A few
  triangles are planted twice, and the lint must report exactly those pairs. The "pile" sample
  puts every triangle on one spot. It needs all pairs, so the candidate cap refuses it
  (`gltf_lint_limit`).
- **Closure** assigns a registry where asset *i* depends on *i+1, i+2, i+3, i+5, i+8*. One level
  reaches every asset through up to five paths. That is the ratio in spec 40 § 10: 100,000
  assets and about 500,000 edges.
- **Terrain** imports a square schema-2 JSON source with counts and bakes a 512 x 512 overview.
  The samples are kept once: two bytes per sample, no second full copy.
- **Package stream** scans one synthetic file through the hygiene policy's streaming window,
  with the bounded-width rules (a planted forbidden string). The default rule set includes
  unbounded name, secret and e-mail patterns. Those refuse any file larger than
  `max_memory_bytes` (32 MiB by default) with `package_hygiene_limit` (`unbounded_regex`)
  rather than scan it partially. `--hygiene-default-rules` measures that refusal.
  By default, streams of 2 GiB and up are sparse files (`--sparse-from BYTES` changes that).
  A sparse file costs no disk space but does not measure storage. The audit's throughput
  targets assume you measure storage throughput separately on the same disk.
- **Logs** sends a burst through two peer logs with the default bounded asynchronous writer
  (256 records, 256 KiB). Every line is written or counted as dropped. The bench reports
  per-enqueue latency percentiles.
- **Warm lint** scans unchanged generated sources twice. The second scan must decode nothing.

## Budget matrix

These are the audit's **proposed** targets. They are not measurements and not hard project caps.
Where spec 40 § 10 is stricter, its target is kept: closure assignment stays at 400 ms or less.
Desktop tools are measured on the desktops (the N150 laptop and the Steam Deck). The phone
measures only the runtime terrain import and logs.

| Workload (size) | N150 laptop | Steam Deck | Test Pixel 9 Pro | Scaling / memory requirement |
|---|---|---|---|---|
| Geometry (100k triangles, robust) | p90 <= 3 s | p90 <= 2 s | unsupported (desktop tool) | candidates about linear; <= 256 MiB charged buffers |
| Closure (100k assets / 500k edges) | p90 <= 400 ms (spec 40) | p90 <= 400 ms (spec 40) | unsupported (desktop tool) | each asset expanded once per walk, each edge once |
| Terrain (4M samples to 512^2) | p90 <= 2 s | p90 <= 1.5 s | p90 <= 3 s | retained samples == source samples |
| Package stream (1 GiB) | >= 30 MiB/s | >= 60 MiB/s | unsupported (desktop tool) | charged memory bounded by the scan window |
| Logs (100k burst) | p99 enqueue <= 100 us | p99 enqueue <= 100 us | p99 enqueue <= 100 us | bounded queued records and bytes; drops counted |
| Warm lint (1k unchanged sources) | p90 <= 1 s | p90 <= 1 s | unsupported (desktop tool) | zero source decodes |

## Measured results

Each table lists only what was measured, with the host and build. A cell with no row is
**unverified**: run the command above on that device.

<!-- Filled from content_scale reports; see the work report for raw JSON paths. -->

### Linux desktop (the test machine, release build)

Pending: see the work report for the run status.

### N150 laptop, Steam Deck, test Pixel 9 Pro

Unverified. The commands above produce the rows; the maintainers run them on the devices.
