# Chunk size budgets

A project keeps its chunk size budgets in `Regia.toml`, under `[content.budgets]`. The same policy is checked
by `regia assets chunks --budget`, by the cook and the package before they report success, and by the editor's
Content Chunks panel (`editor.content_chunks_state` `budget`). Command-line flags are explicit overrides on top of
it. Spec 40 § 11, CT-27, ADR-8699.

## The policy

```toml
[content.budgets]
measure = "disk"          # disk (pak bytes, the download) or cooked (decompressed cooked bytes); default disk
max_size = "64MiB"        # each chunk
max_total = "1GiB"        # all chunks together
chunks = { arena = "8MiB" }

[content.budgets.targets.android]
max_size = "32MiB"
max_total = "512MiB"
chunks = { arena = "4MiB" }
```

Sizes are byte counts or take `K`/`KiB`, `M`/`MiB`, `G`/`GiB`, `T`/`TiB` (binary). They are parsed exactly: a
fraction rounds down to whole bytes, and a size past `u64::MAX` bytes (`16777216T` is 2^64) is an error, never
clamped. Every key is optional; a project without `[content.budgets]` has no budget and its cook behaves as before.
An unknown key (`max_sizes`) is an error (`content_budget_policy`), so a typo never turns a budget off silently. So is
a `targets.<platform>` table whose name is not a cook platform (`linux`, `windows`, `android`, `macos`, or the host's
own OS tag): `targets.andriod` or `targets.Linux` would never apply, and the real platform would keep the looser
project limit (ADR-8699).

`[content.budgets]` is a table of the project manifest, not a new file format. Projects with older manifests load
unchanged.

### Precedence

For each chunk, the first layer that sets a limit wins:

1. `--max-size` (every chunk; command line only)
2. `[content.budgets.targets.<platform>] chunks.<chunk>`
3. `[content.budgets] chunks.<chunk>`
4. `[content.budgets.targets.<platform>] max_size`
5. `[content.budgets] max_size`

The total: `--max-total`, then the target's `max_total`, then the project's. The measure: `--measure`, then the
target's, then the project's, then `disk`. Each limit is reported with its `source`: `cli`, `target_chunk`, `chunk`,
`target`, `project`, or `android_pack_cap`.

On `android` with the disk measure, a fast-follow or on-demand pack's limit is the smaller of its budget and the
store cap `[content] android_pack_max_size` (source `android_pack_cap`). A budget never loosens the store cap; the
cook's own `pack_limit` check of the store caps still runs.

A chunk that the policy names but the build does not have is listed in `unknown_chunks` (a warning in the text form).

## Measurement and evidence

- `disk`: the pak's length. The paks must belong to the current build: the pak directory's content manifest must
  be the target's, its build id must end in the current cook's hash (BLAKE3 of the cooked cache's
  `asset_manifest.bin`; with no `asset_manifest.bin` (or one over 256 MiB) there is no current cook, so every pak is `stale`,
  `build_id`), and the pak must have the manifest's length and BLAKE3. A pak that fails any of these
  is `stale` (`content_size_stale`, with `evidence_detail` `no_manifest`, `target`, `build_id`, `not_in_manifest`,
  `size` or `hash`). When `[content] trusted_keys` is configured, the editor's Content Chunks refresh also
  verifies the detached Ed25519 manifest signature (`content-manifest.ron.sig`) before it trusts the manifest.
  A missing or bad signature is `content_signature_missing` or `content_signature_invalid`, not `stale`.
  `regia assets chunks --budget`, the cook and the package bind paks by length, build id, target and BLAKE3;
  they do not verify that signature. A chunk with no pak is `missing` (`content_size_unmeasured`); it is never
  counted as zero. An
  unreadable manifest or pak is `unknown` (`content_size_unknown`). Non-fresh disk measurements never publish
  untrusted byte sizes (`bytes` is `null` and excluded from `total.bytes`). Each of these fails the check, whether
  or not the chunk has a limit.
- `cooked`: the decompressed cooked bytes of every asset the chunk's pak stores: each asset's cooked file length in
  the cooked cache (the bytes the pack writes), or the registry's recorded size when the file is not there. With
  `shared = "base"` a shared dependency counts once, in `base`; with `shared = "duplicate"` it counts once in each
  chunk that stores a copy. This is a data size. It is not a resident-memory (RSS) or VRAM estimate, and no report
  labels it as one.

`regia assets chunks --budget`, the package and the editor's Content Chunks refresh all hash every pak with BLAKE3
(and the editor refresh verifies detached Ed25519 manifest signatures when `[content] trusted_keys` is configured).
Only the cook skips the second BLAKE3 pass for paks it has just written (lengths, target and build still bind them).

The total, and each chunk's cooked sum, are summed with overflow detection: a sum past 64 bits saturates (a chunk
reads `18446744073709551615`) and fails with `content_size_overflow`; it never aborts the CLI or the editor.
A chunk at exactly its limit passes; one byte over fails.

## CLI

```sh
regia assets chunks --platform android --budget                      # the project's policy for android
regia assets chunks --platform android --budget --json > before.json
regia assets chunks --platform android --max-size 150MiB --json       # override every chunk's limit
regia assets chunks --platform android --baseline before.json --json  # contributor diff since before.json
```

`--max-size`, `--max-total` and `--baseline` imply `--budget`. Any problem prints the table (or the JSON) and exits
1 with the first problem's code.

The JSON (`report_version` 1):

```json
{ "report_version": 1, "target": "android", "measure": "disk", "measure_source": "project",
  "measure_description": "pak bytes on disk (download size)",
  "evidence": { "cook_hash": "1a2b3c4d5e6f", "manifest_build_id": "1.2.0-7-1a2b3c4d5e6f", "manifest_hash": "..." },
  "chunks": [ { "name": "base", "delivery": "install", "bytes": 412345678, "evidence": "fresh",
                "evidence_detail": null, "limit": { "bytes": 157286400, "source": "target" },
                "over": true, "code": "content_size_budget" } ],
  "total": { "bytes": 412345678, "overflow": false, "complete": true,
             "limit": { "bytes": 1073741824, "source": "project" }, "over": false },
  "over_budget": ["base"], "unknown_chunks": [],
  "problems": [ { "code": "content_size_budget", "chunk": "base", "message": "..." } ], "ok": false,
  "size_map": { "base": { "assets/ui/menu.png": 1234 } }, "size_map_measure": "cooked",
  "contributor_diff": null }
```

`size_map` is every chunk's assets with their cooked bytes, duplicates included (the panel's size map, which adds up
to the chunk's cooked bytes). With `--baseline FILE` (an
earlier `--json` report of the same target and measure), `contributor_diff` lists the assets whose cooked bytes
changed, were added or were removed, largest change first (50 listed; `changed`, `grown_bytes` and `shrunk_bytes`
cover all). Unchanged artifacts give `changed: 0` and an empty list. A baseline of another report version, target or
measure fails with `content_budget_baseline`.

`regia assets chunks --json` (without `--budget`) adds the same evaluation as `budget` when the project has a policy.

## Cook and package

`regia cook` (and the pack step of `regia package`) checks the policy after the paks are written and fails with the
first problem's code before it reports success. `regia package` checks again, with BLAKE3, right before it stages the
paks, so a pak changed since the cook fails with `content_size_stale`. The message ends with every problem, one per
line, each led by its code.

## Editor

Project Settings has a `[content.budgets]` section: a target box (empty = every target), the measure, each chunk's
and the total's budget, and one budget per chunk. A field that does not parse yet keeps its text and writes nothing.
Saving validates the policy (`content_budget_policy`).

The Content Chunks panel shows a Budget column (limit, source, and `OVER`, `missing`, `stale` or `unknown`), the
measure of the budget, and every problem. The size bars show disk or cooked bytes; the cooked bars are labelled
"Cooked (decompressed)".

| Method | Params | Result |
|---|---|---|
| `editor.content_chunks_set_budget` | `target?`, `chunk?`, `max_size?`, `max_total?`, `measure?`, `platform?` | `{ saved, target, chunk, budget, budget_error, error }` |
| `editor.content_chunks_state` | (as before) | adds `budget` (the JSON above, without `size_map`), `budget_error`, `show_measure` (`disk` or `cooked`), `refresh_status` (`idle`, `running`, `valid`, `canceled`, `failed`) |

`editor.content_chunks_set_budget` writes one key per param (an empty string or `null` removes it), validates,
saves as one undo entry, recomputes the panel and returns its budget. `show` of `editor.content_chunks_state` takes
`cooked` (or the old `memory`).

## Error codes

| Code | Meaning and fix |
|---|---|
| `content_size_budget` | A chunk or the total is over its limit. Shrink the chunk (the contributor diff names what grew) or raise the budget. |
| `content_size_unmeasured` | Disk measure and a chunk has no pak. Cook or package first, or measure `cooked`. |
| `content_size_stale` | A pak exists but is not the current build's (`evidence_detail` says why). Cook or package again. |
| `content_signature_missing` | `[content] trusted_keys` requires signed manifests and `content-manifest.ron.sig` is absent. Sign the manifest with `regia assets sign`. |
| `content_signature_invalid` | `content-manifest.ron.sig` is malformed, signed by an untrusted key, or does not match `content-manifest.ron`. Re-sign with a trusted key. |
| `content_size_unknown` | The content manifest or a pak could not be read. Check the file and its permissions. |
| `content_size_overflow` | The sum of the chunks overflowed 64 bits. |
| `content_budget_policy` | `[content.budgets]` is malformed: an unknown key, a size or measure that does not parse, `max_total` or `measure` on a chunk, a target that is not a cook platform, or a size past `u64::MAX` bytes. |
| `content_budget_baseline` | `--baseline` is not a report of this version, target and measure, or has no `size_map`. |

## Verification recipe (agent)

1. `editor.content_chunks_set_budget { "chunk": "arena", "max_size": "8MiB" }`; then
   `wait_until` `editor.content_chunks_state` `budget.chunks[name=arena].limit.source == "chunk"`.
2. `editor.content_chunks_set_budget { "target": "android", "chunk": "arena", "max_size": "4MiB" }`;
   `expect` the android view (`editor.content_chunks_state { "platform": "android" }`) to report source
   `target_chunk`, and `regia assets chunks --platform android --budget --json` to report the same limit.
3. Cook; change one byte of `build/paks/<platform>/arena.fpak`; `regia assets chunks --budget` exits 1 with
   `content_size_stale` (`evidence_detail` `hash`).
4. `regia assets chunks --budget --json > a.json`, then `--baseline a.json`: `contributor_diff.changed` is 0.

The integration tests are `crates/regia_cli/tests/chunk_project_budgets.rs` and the panel's
`budget_layers_match_the_cli_resolver_and_set_budget_writes_them`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.content_chunks_set_budget
```
