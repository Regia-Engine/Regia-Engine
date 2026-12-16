# Asset path redirects

Moving or renaming an asset (the editor's move, `regia_asset::project_ops::move_asset`) records its
old path in the project's redirect table `assets/.redirects.ron` v1
([`docs/formats/asset-redirects-ron.md`](../../docs/formats/asset-redirects-ron.md), ADR-14445). A
scene, prefab or script that still names the old path loads the moved asset, and a cooked pak
carries the redirects of the assets it holds. The rules:

- A real asset at a path wins over a redirect from that path.
- Moving an asset twice leaves one redirect per old path, each pointing at the current path (a
  chain never forms); moving it back to an old path drops that redirect.
- A table whose redirects form a cycle does not load (`redirects_invalid`). When the mounted paks'
  tables are merged with the project's, an entry that would close a cycle is dropped with a warning.

`assets.redirects` needs the `read` permission, `assets.remove_redirect` the `assets` permission.

## `assets.redirects`

```json
{"jsonrpc":"2.0","id":1,"method":"assets.redirects","params":{"to":"assets/rock.png"}}
{"jsonrpc":"2.0","id":1,"result":{"file":"assets/.redirects.ron","count":3,"redirects":[
  {"from":"assets/old/rock.png","id":"5d0c8a3e-0b8e-4d4f-9a65-2f1c3e4d7f10","to":"assets/rock.png"}]}}
```

- `to` (optional): list only the old paths that lead to this asset (under `assets/`; the prefix
  may be left out).
- `count` is the size of the whole table; `redirects` is sorted by `from`. A project with no table
  answers `count: 0`.

## `assets.remove_redirect`

```json
{"jsonrpc":"2.0","id":2,"method":"assets.remove_redirect","params":{"from":"assets/old/rock.png"}}
{"jsonrpc":"2.0","id":2,"result":{"from":"assets/old/rock.png","removed":true,"count":2}}
```

- `from` (required): the old path whose redirect to drop (under `assets/`; the prefix may be left
  out).
- Drop a redirect once nothing names the old path (search the project for it first). The table is
  saved (an empty table removes the file) and the asset server's redirects are reloaded. A path with
  no redirect answers `removed: false` and writes nothing.

## `regia assets fix-redirects`

`regia assets fix-redirects [--project DIR] [--dry-run] [--json]` rewrites the project's own `.ron`
files (under `assets/`, `.meta` sidecars and hidden entries skipped) so a string that names a
redirected old path names the asset's current path, with the same rule as a move. It skips, and
lists, a redirect whose old path holds a real file again and one whose target is not on disk. The
table is not edited: code, saves and other projects may still name the old path. Prune an entry with
`assets.remove_redirect` once nothing needs it. `--json` prints
`{ dry_run, redirects, rewritten: [{ file, from, to }], shadowed, missing_target }`. A table that does
not read or parse fails with `redirects_invalid`, a file that cannot be written with `redirects_write_failed`.

## Error codes

| code | meaning |
|---|---|
| `redirects_invalid` | `assets/.redirects.ron` does not read or parse, forms a cycle, or names a newer version. Nothing was written. |
| `redirects_write_failed` | `assets.remove_redirect`: the table could not be saved. |

A missing `from` or a parameter of the wrong type is the universal `F0002`.
