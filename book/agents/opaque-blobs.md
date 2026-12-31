# Opaque blobs in chunk paks (agents)

A project that builds its own binary files (a baked material, a height array, a metadata bundle) ships
them in a chunk pak through a `.blob.ron` descriptor (`opaque-blob` v1,
[`docs/formats/opaque-blob.md`](../../docs/formats/opaque-blob.md), ADR-13213). The cook wraps the named
file as one FCKD entry at a declared manifest path, with the descriptor's `.meta` id, and the normal chunk
writer puts it in the declared chunk's pak, the content manifest's hash and the pak's registry sibling. The
[user guide](../user-guide/opaque-blobs.md) has the task steps. The `agent.guide` topic is `opaque-blobs`.

No new protocol method: the entries show up through the existing content and asset methods.

## Descriptor

```ron
(
    format_version: 1,
    source: "data/maps/m1/terrain.tpak",
    path: "maps/m1/cooked/terrain/terrain.tpak",
    compress: false,
    chunk: "map_m1",
)
```

- `source`: a project-relative file. It may be outside `assets/` (a generated `data/` tree).
- `path` (default: the `source` path): the manifest path of the cooked entry. It must not be under `assets/`.
- `compress` (default `true`): `false` gives the type path `regia_asset::OpaqueBlobStored`, which every pak
  stores raw: `PakReader::read_raw` returns the FCKD bytes with no lz4 step, and
  `regia_asset::decode_cooked_file` returns the source bytes unchanged. `true` gives
  `regia_asset::OpaqueBlob`, compressed like any entry when the pak is.
- `chunk` (default empty): the chunk the entry ships in. Empty leaves it to the chunk rules.

The descriptor sits anywhere under `assets/`; its own path is not a manifest entry. Commit its `.meta`: the
id is stable across cooks, a changed `source` and a moved `path`.

## Chunk placement

A declared `chunk` places the entry before any rule selector is tried, at that chunk's rule priority. The
chunk needs a `[cook.chunks.<name>]` rule in `Regia.toml`; `base` works without one. In
`content = "closure"` mode the entry is a root, so it ships even though nothing references it. The registry
record carries the tags `importer=opaque_blob` and `cook_chunk=<chunk>`.

`content.why` takes the declared path as written:

```json
{"jsonrpc":"2.0","id":1,"method":"content.why","params":{"asset":"maps/m1/cooked/terrain/terrain.tpak"}}
{"jsonrpc":"2.0","id":1,"result":{"asset":"maps/m1/cooked/terrain/terrain.tpak","id":"6f1c…","chunk":"map_m1","reason":"rule","via":["maps/m1/cooked/terrain/terrain.tpak"],"rule":{"chunk":"map_m1","index":1,"selector":"tag:cook_chunk=map_m1"}}}
```

The `rule.index` is one past the rule's own selectors (its `include`, `tags` and `entry` lists in that
order), and `chunk-why.bin` lists the selector `tag:cook_chunk=<chunk>` at that index. `regia assets why
<path>` prints the same answer from the cook's registry. `content.chunks` and `content.chunk` report the
chunk's file, size and hash as for any chunk.

## Incremental cooks

The source file's BLAKE3 is part of the descriptor's cache key: a changed source re-cooks, an unchanged
one is skipped. A changed `path` moves the entry (same id; the old path leaves the manifest and the
registry). A deleted descriptor removes its entry. The live asset watcher does not re-cook a descriptor
(`SourceKind::Other`): run `regia cook` after a change.

## Error codes

| Code | Where | Meaning |
|---|---|---|
| `opaque_blob_parse` | cook error for the descriptor | Over 64 KiB, not UTF-8, not valid RON for the format, or an unknown field. |
| `opaque_blob_version` | cook error for the descriptor | `format_version` is 0 or newer than this build reads. |
| `opaque_blob_bad_path` | cook error for the descriptor | `source` or `path` is not a canonical project-relative path. |
| `opaque_blob_path_in_assets` | cook error for the descriptor | `path` is under `assets/`. |
| `opaque_blob_bad_chunk` | cook error for the descriptor | `chunk` is not a valid chunk name. |
| `opaque_blob_source_missing` | cook error for the descriptor | The `source` file cannot be read. |
| `opaque_blob_path_taken` | cook error for the later descriptor | Two descriptors declare the same `path`; the path keeps the earlier one's entry. |
| `chunk_declared_missing` | chunk assignment fails | The declared chunk has no `[cook.chunks.<name>]` rule. |

## Limits

The cook reads the whole source into memory and holds it about twice while it writes the cooked file and
the pak entry; a multi-gigabyte source needs that much free memory on the cook host.

## Checks

- `cargo test -p regia_asset_pipeline --test cook_opaque_blob`: a stored blob lands raw in its declared
  chunk pak and the manifest, registry, content manifest and pak registry agree; compression, rule
  placement, recook, duplicate path, bad descriptor and missing chunk cases.
- `cargo test -p regia_asset --lib opaque_blob`, `cargo test -p regia_asset --lib content::why`.
- `cargo test -p regia_agent_content --lib why_answers_an_opaque_blob_outside_assets`,
  `cargo test -p regia_agent --lib opaque_blobs_guide`.
