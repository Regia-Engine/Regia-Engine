# Web page scene index (`web-scene`, `regia.web_scene/1`)

`regia-web-scene.json` in a page pack: the scene a web page opens, the cooked files it ships as chunk files, and where
each asset is in them (ADR-17446, spec 141 § 2.4). Written by `regia package --target web` when `Regia.toml` has
`[web.page]`. Read by `regia_asset::web::WebPageScene::parse`, which builds on wasm32. Registry name `web-scene`,
version 1.

The index changes no cooked format: a `.fpak` or `.vgpack` ships byte for byte, split into chunks.

## Fields

Pretty-printed JSON with a trailing LF. The same cooked files give the same bytes.

| Field | Meaning |
|---|---|
| `schema` | `"regia.web_scene/1"` |
| `format_version` | `1`; read before the full parse, a newer file is refused as `web_scene_newer` |
| `name` | scene name: letters, digits, `.`, `_`, `-` |
| `scene` | path of the asset to open first; always in `startup` |
| `range_mode` | `"chunk_files"`: one request for each chunk file. `"range"` (HTTP Range on whole files) is valid, and the packager does not write it |
| `packs[]` | one entry for each cooked file, sorted by `file`: `{version, file, size, hash, chunk_size, chunks[]}`. `version` is the chunk list's own version, 1. `hash` is the BLAKE3 of the whole file and `chunks[]` the BLAKE3 of each chunk, lowercase hex |
| `assets[]` | every asset, sorted by `entry.path`: `{pack, role, deps[], low_variant, entry}` |
| `startup[]` | asset paths that load before the scene is shown, sorted |
| `cells[]` | streamed cells `{name, assets[]}`; the packager writes none |

Chunk `i` of a cooked file is `packs/<file>.c<i>`, with `i` in five digits.

`role` is `gameplay`, `collision`, `visual`, `audio` or `ui`. The packager takes it from the path and the cooked type;
an asset it does not recognize is `gameplay`. `deps[]` and `low_variant` are paths in the same index; the packager
writes them empty.

`entry` is what the cooked file records: `{id, path, type_path, offset, compressed_size, uncompressed_size, compressed,
entry_hash}`. A `.vgpack` is one asset of type `webvg-pack` that covers the whole file.

A reader refuses unknown fields, unsorted lists, a range outside its file and a path that is not listed
(`web_plan_invalid`).

## Example

`crates/regia_agent/tests/fixtures/format-corpus/web-scene/v1.json` is a full file.

```json
{
  "schema": "regia.web_scene/1",
  "format_version": 1,
  "name": "beach",
  "scene": "assets/scenes/beach.glb#prefab/model",
  "range_mode": "chunk_files",
  "packs": [
    {
      "version": 1,
      "file": "beach-0f3a9c51d2e47b86.fpak",
      "size": 4500,
      "hash": "0f3a9c51d2e47b860f3a9c51d2e47b860f3a9c51d2e47b860f3a9c51d2e47b86",
      "chunk_size": 262144,
      "chunks": ["0f3a9c51d2e47b860f3a9c51d2e47b860f3a9c51d2e47b860f3a9c51d2e47b86"]
    }
  ],
  "assets": [
    {
      "pack": "beach-0f3a9c51d2e47b86.fpak",
      "role": "gameplay",
      "deps": [],
      "low_variant": null,
      "entry": {
        "id": "6f1d2c3b-4a59-6877-8695-a4b3c2d1e0f1",
        "path": "assets/scenes/beach.glb#prefab/model",
        "type_path": "regia_asset::ModelPrefab",
        "offset": 4096,
        "compressed_size": 14,
        "uncompressed_size": 14,
        "compressed": false,
        "entry_hash": 1311768467463790320
      }
    }
  ],
  "startup": ["assets/scenes/beach.glb#prefab/model"],
  "cells": []
}
```

## Versioning

v1 is the first version (ADR-17446), so there is no migrator. `regia upgrade-project` lists the file and changes
nothing. A new field or shape is a new version with a migrator and a new corpus file. The corpus check and the seeded
mutation test (`web_scene_index_never_panics`) run in `regia_cli`.
