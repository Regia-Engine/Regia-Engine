# Media catalog

A move in the editor updates references and leaves a redirect ([Asset path redirects](asset-redirects.md)). A move made
outside it, in a file manager, an art tool or a merge, leaves the old path dead. The media catalog
`config/media_catalog.ron` v1 ([`docs/formats/media-catalog-ron.md`](../../docs/formats/media-catalog-ron.md),
ADR-16868) records the path, content key (BLAKE3 of the bytes) and size of each image, model, sound, video, font and
light profile under the watched folders, so a lost file can be found again.

A project has no catalog until the first `assets.media_scan`. From then on the editor scans when the project opens and
after each change in `assets/`, and posts a "Missing media" notification for a new loss. Commit the file with the
project.

`assets.media_list` needs the `read` permission; the other three need `assets`. Scans run one at a time: a call that
meets a running scan answers `media_catalog_busy`.

## `assets.media_scan`

```json
{"jsonrpc":"2.0","id":1,"method":"assets.media_scan","params":{"folders":["assets/art"]}}
{"jsonrpc":"2.0","id":1,"result":{"file":"config/media_catalog.ron","folders":["assets/art"],"count":2,"missing":1,
  "scan":{"files":1,
    "counts":{"added":1,"changed":0,"missing":1,"returned":0,"moved":0,"refused":0,"unreadable":0},
    "added":["assets/art/props/rock.png"],"changed":[],"missing":["assets/art/rock.png"],"returned":[],
    "moved":[],"refused":[],"unreadable":[]}}}
```

- `folders` (optional): the watched folders from now on, `assets` or folders under it. Media outside them leaves the
  catalog. Without it the folders stay as they are; a new catalog watches `assets`.
- `scan` lists what changed, at most 200 paths per list; `counts` has the full numbers. `returned` files were missing and
  are back. `moved` files followed a redirect the editor recorded. `refused` files have a name or a link the path
  rules refuse (`path_reason`), and `unreadable` files keep their entry as it was.
- A scan never relinks.

## `assets.media_list`

```json
{"jsonrpc":"2.0","id":2,"method":"assets.media_list","params":{}}
{"jsonrpc":"2.0","id":2,"result":{"file":"config/media_catalog.ron","folders":["assets/art"],"count":2,"missing":1,
  "truncated":false,"media":[
  {"path":"assets/art/rock.png","key":"2d3adedff11b61f14c886e35afa036736dcd87a74d27b5c1510225d0f592e213","size":11,
   "missing":true,"matches":[{"path":"assets/art/props/rock.png","by":"content_key"}]}]}}
```

- `all` (optional): list the present media too. The default is the missing media only.
- `limit` (optional): at most this many rows, 0 to 10000 (default 200). `truncated` says that it cut the list.
- `matches` are the present files a relink would consider. `by` is `content_key` or `name_and_size`.
- The answer is the catalog as the last scan left it. Call `assets.media_scan` first when no editor is running.

## `assets.media_relink`

```json
{"jsonrpc":"2.0","id":3,"method":"assets.media_relink","params":{"path":"assets/art/rock.png"}}
{"jsonrpc":"2.0","id":3,"result":{"dry_run":false,
  "relinked":[{"from":"assets/art/rock.png","to":"assets/art/props/rock.png","by":"content_key","sidecar":"moved"}],
  "ambiguous":[],"unmatched":[],
  "rewritten":[{"file":"assets/levels/cave.level.ron","from":"assets/art/rock.png","to":"assets/art/props/rock.png"}],
  "scan":{"files":1,
    "counts":{"added":0,"changed":0,"missing":0,"returned":0,"moved":0,"refused":0,"unreadable":0},
    "added":[],"changed":[],"missing":[],"returned":[],"moved":[],"refused":[],"unreadable":[]}}}
```

- `path` (optional): only this missing file. Without it every missing file is tried.
- `to` (optional, with `path`): the present file to use, in place of a search. `by` is then `chosen`.
- `dry_run` (optional): report what would be relinked and write nothing.

The call scans first, then matches each missing file:

1. A present file with the same content key. When several have it, the one with the same file name.
2. Otherwise a file with the same name and size, if it turned up after the loss and is the only one.

A renamed file with other bytes is never taken. Equal matches are listed under `ambiguous` and left alone: choose one
with `path` and `to`. For each relinked file a `.meta` left at the old path moves beside the new one, so the asset keeps
its id; a redirect leads the old path to the new one; and the project's `.ron` files under `assets/` name the new path.
`sidecar` is `moved`, `at_target` (only the new file had one), `both` (neither was touched) or `absent`.

## `assets.media_forget`

```json
{"jsonrpc":"2.0","id":4,"method":"assets.media_forget","params":{"path":"assets/art/old_sign.png"}}
{"jsonrpc":"2.0","id":4,"result":{"path":"assets/art/old_sign.png","count":1,"missing":0}}
```

- `path` (required): a missing file that was deleted on purpose. A file that is there is refused (`media_not_missing`),
  because the next scan would add it again.

## Error codes

| code | meaning |
|---|---|
| `media_path_refused` | A path in the call or in the catalog fails the project path rules or is not under `assets/`. `data.path_reason` names the rule (`path_parent`, `path_absolute`, `path_device`, `path_outside_assets`, …). Nothing was written. |
| `media_catalog_invalid` | `config/media_catalog.ron` does not parse, lists a path twice, or names another version. Nothing was written. |
| `media_catalog_unreadable` | The catalog could not be read, is too large, or leads out of the project. |
| `media_catalog_busy` | Another scan of the project is running. Call again when it is done. |
| `media_unknown` | `path` is not in the catalog. |
| `media_not_missing` | The file at `path` is there. |
| `media_target_unknown` | `to` is not a present file of the catalog, or came without `path`. |
| `redirects_invalid` | `assets.media_relink`: `assets/.redirects.ron` does not load. Nothing was relinked. |
| `media_write_failed` | The catalog, a `.meta`, the redirect table or a reference could not be written. |

A missing `path` in `assets.media_forget`, a parameter of the wrong type or a `limit` over 10000 is the universal `F0002`.
