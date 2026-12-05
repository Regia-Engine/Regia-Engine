# .blob.ron — opaque blob descriptor v1

Example: `docs/formats/opaque-blob.example.blob.ron`. Reader: `regia_asset::opaque_blob::OpaqueBlobDesc::from_ron`.
Cooker: `regia_asset_pipeline::cook` (importer `opaque_blob`). Guide pages: `book/agents/opaque-blobs.md`,
`book/user-guide/opaque-blobs.md`. Decision: ADR-13213.

## Purpose

A project that builds its own binary data (a baked material, a height array, a metadata bundle) and wants it shipped in
a chunk pak next to the engine's cooked assets writes one descriptor per file. The cook reads the named file as it is,
wraps it as one FCKD cooked entry, and records it in the cooked manifest, the asset registry and, through the chunk
rules, in a chunk pak, its content-manifest hash and the pak's registry sibling. Runtime code reads the entry by its
manifest path or id like any other pak entry (`PakReader::read_raw`, `read_decompressed`, the asset VFS).

## File

A RON struct anywhere under `assets/`, named `<anything>.blob.ron` (case-insensitive suffix). At most 64 KiB.

```ron
(
    format_version: 1,
    source: "data/maps/m1/terrain.tpak",
    path: "maps/m1/cooked/terrain/terrain.tpak",
    compress: false,
    chunk: "map_m1",
)
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `format_version` | u32 | 1 | Read before the typed parse; a newer version is refused with `opaque_blob_version`. |
| `source` | string | required | Project-relative path of the file to carry (`/`-separated). It may be outside `assets/`. |
| `path` | string | `""` | Manifest path of the entry in the cooked manifest, registry and pak; empty means the same as `source`. Not under `assets/` (that tree holds cooked sources, whose manifest paths are their own). |
| `compress` | bool | `true` | `false` stores the entry raw in every pak (no lz4), so the runtime maps it without a copy. |
| `chunk` | string | `""` | The chunk the entry ships in. Empty leaves it to the chunk rules like any asset. |

Unknown fields are refused. Both paths are canonical project-relative paths: no leading `/`, no `\`, no `#`, no `..`,
no empty or `.` segments.

## Cooked entry

- **Id:** the descriptor's `.meta` id (importer `opaque_blob`), stable across cooks and across a change of `path` or
  `source`. Commit the `.meta` with the descriptor.
- **Payload:** the source file's bytes, unchanged, after the FCKD header (`regia_asset::decode_cooked_file`).
- **Type path:** `regia_asset::OpaqueBlob`, or `regia_asset::OpaqueBlobStored` when `compress: false`. The pak writer
  never compresses an `OpaqueBlobStored` entry, whatever the chunk's or the build's compression setting.
- **Manifest:** one entry at `path`. The descriptor itself has no manifest entry.
- **Registry:** a record at `path` with the tags `importer=opaque_blob` and, when `chunk` is set,
  `cook_chunk=<chunk>`.
- **Chunk:** a `cook_chunk` tag places the entry in that chunk before any rule selector. The chunk must have a
  `[cook.chunks.<name>]` rule (or be `base`); otherwise the assignment fails with `chunk_declared_missing`. In
  `content = "closure"` mode a declared entry is a root, so it ships. `content.why` reports the rule with the selector
  `tag:cook_chunk=<chunk>`, listed after the rule's own selectors.

## Incremental cooks

The descriptor always re-runs its importer (it is a small `.ron`); the source file's BLAKE3 is part of the cache key,
so a changed source re-cooks and an unchanged one is skipped by the ledger. Changing `path` moves the entry (same id;
the old path leaves the manifest and the registry). Deleting the descriptor removes the entry. Two descriptors that
declare the same `path`: the later one in cook order is a cook error, `opaque_blob_path_taken`, and the path keeps
the earlier one's entry.

## Errors

| Code | When |
|---|---|
| `opaque_blob_parse` | Over 64 KiB, not UTF-8, not valid RON for the format, or an unknown field. |
| `opaque_blob_version` | `format_version` is 0 or newer than this build reads. |
| `opaque_blob_bad_path` | `source` or `path` is not a canonical project-relative path. |
| `opaque_blob_path_in_assets` | `path` is under `assets/`. |
| `opaque_blob_bad_chunk` | `chunk` is not a valid chunk name. |
| `opaque_blob_source_missing` | The `source` file cannot be read (cook error for that descriptor). |
| `opaque_blob_path_taken` | Two descriptors declare the same `path` (a cook error for the later one). |
| `chunk_declared_missing` | The declared `chunk` has no `[cook.chunks.<name>]` rule (chunk assignment fails). |

## Limits

The cook reads the whole source file into memory and holds it about twice while it writes the cooked file and the pak
entry. Multi-gigabyte sources need that much free memory on the cook host.

## Versions

| Version | Change |
|---|---|
| 1 | First version (ADR-13213). |
