# Shipping your own binary files in a chunk

<!-- index: Opaque blob -->
<!-- index: .blob.ron | see: Opaque blob -->

Some games build data the engine has no importer for: a baked material bank, an exact height array, a
metadata bundle. A `.blob.ron` descriptor tells `regia cook` to carry such a file into a chunk pak as it is.
The entry gets a stable asset id, appears in the cooked manifest and the asset registry, and is counted in
the chunk's hash in `content-manifest.ron`, so chunk delivery and patching treat it like any other asset.

Format: [`docs/formats/opaque-blob.md`](../../docs/formats/opaque-blob.md). Agent page:
[Opaque blobs in chunk paks (agents)](../agents/opaque-blobs.md).

## 1. Write the descriptor

Put one descriptor per file anywhere under `assets/`, for example
`assets/maps/m1/terrain.blob.ron`:

```ron
(
    format_version: 1,
    source: "data/maps/m1/terrain.tpak",
    path: "maps/m1/cooked/terrain/terrain.tpak",
    compress: false,
    chunk: "map_m1",
)
```

- `source` is the file to ship, relative to the project root. It can live outside `assets/`, for
  example in a folder your own build tool writes.
- `path` is the name the entry has in the cooked manifest and the pak. Pick a path outside `assets/`.
- `compress: false` stores the entry raw in every pak, so the runtime can read it without a decompress
  copy. Leave it out (or set `true`) for data that compresses well.
- `chunk` names the chunk the entry ships in. Leave it out to place the entry by the chunk rules.

## 2. Add the chunk rule

The declared chunk needs a rule in `Regia.toml` (`base` works without one):

```toml
[cook.chunks.map_m1]
include = ["levels/m1/**"]
delivery = "on_demand"
```

A declared chunk with no rule fails the cook with `chunk_declared_missing`.

## 3. Cook and check

```sh
regia cook
regia assets why maps/m1/cooked/terrain/terrain.tpak
```

`regia assets why` prints the chunk and the rule selector `tag:cook_chunk=map_m1`. Commit the descriptor's
`.meta` file: it holds the asset id, which stays the same across cooks, a changed source file and a changed
`path`.

## 4. Read it at run time

The entry is an FCKD cooked file like any other. Read it by path or id through the asset server's pak, or
directly:

<!-- ignore-reason: `pak_path` and `id` are the game's own pak file and asset id -->
```rust,ignore
let pak = regia_asset::pak::PakReader::open(&pak_path)?;
let raw = pak.read_raw(id)?; // stored entry: no lz4 step
let (_header, bytes) = regia_asset::decode_cooked_file(&raw)?;
```

`bytes` are the source file's bytes, unchanged.

## Notes

- After you change a source file, run `regia cook` again; the live watcher does not re-cook descriptors.
- When two descriptors declare the same `path`, the cook reports `opaque_blob_path_taken` for the later one
  and keeps the earlier one's entry.
- The cook holds the whole file in memory, about twice over, while it writes the entry. Files of several
  gigabytes need that much free memory on the cook machine.
