# Out-of-process add-on packages

An **out-of-process add-on** is an extension directory (`regia-plugin.toml`) that the editor can
install into the user extensions folder. Install records the id, the version, the publisher and a
package hash. The hash and the publisher are a record only: this build does not check a signature.

`plugin.install`, `plugin.uninstall` and `plugin.update` need the `build` permission. The CLI
commands are `regia plugin install`, `regia plugin uninstall` and `regia plugin update`. They do
not take `--project`. `--user-dir` selects the user directory; without it the engine user
directory is used.

## What install does

1. The package is checked the way `regia plugin check` checks an enabled extension. An error
   blocks the install, except `engine_incompatible` (the editor version is outside `[engine]`)
   and `linked_not_enabled`. Those two are recorded anyway; launch refuses the window later.
2. The tree is copied to `<user_dir>/extensions/<id>/`. A second install of the same id, or a
   destination that already exists, is `addon_already_installed` and copies nothing.
3. `<user_dir>/installed-addons.toml` gains one `[[addon]]` row: `id`, `version`, `publisher`,
   `package_hash`. The hash is BLAKE3 over the regular files in sorted relative-path order
   (path, a NUL, the byte length as a little-endian `u64`, then the bytes). A symlink is
   `path_escape` and is not followed.

`plugin.update` replaces a recorded id with another directory of the same id. The package's id
must match the `id` argument (`addon_id_mismatch` otherwise, and nothing is replaced). When the
publisher or the package hash differs from the recorded row, the result's `warnings` contains
`publisher changed from \`old\` to \`new\`` or `package hash changed from \`old\` to \`new\``.
The update still installs. `plugin.uninstall` removes the directory and the row. A directory
that was copied by hand, with no row, is not an install: uninstall answers `addon_not_installed`.

A plain folder of `<id>.tool.toml` files under `<user dir>/tools/` is unchanged. Install does
not require an `[[editor_tool]]` table.

## Archives

`plugin.install` and `plugin.update` take a `path` that is a directory. A path whose file name
ends in `.tar.gz`, `.tgz` or `.zip` answers `addon_archive`. `regia plugin install <archive>`
and `regia plugin update <id> <archive>` unpack `.tar.gz`, `.tgz` and `.zip` first, then run
the same check and copy.

## Editor tools shipped in the package

`regia-plugin.toml` may list `[[editor_tool]]` with `manifest = "tools/<id>.tool.toml"`. When
the extension is enabled (or `auto_enable`, and not disabled), those manifests join tool
discovery after `<project>/.regia/tools/` and `<user dir>/tools/`, and before `REGIA_TOOL_PATH`.
The first id wins, so a project or user file overrides the packaged copy. A packaged tool uses
the package `[engine]` window (`min_version`, `max_version`, inclusive). A folder manifest uses
`[requires] regia` instead. Outside the window or the range the tool stays in `editor.tool_list`
with `launchable` false and one `reason`; `editor.tool_launch` answers `tool_version_range`.

## Methods

| Method | Permission | Params | Result |
|---|---|---|---|
| `plugin.install` | build | `path`, `user_dir` (optional) | `id`, `version`, `publisher`, `package_hash`, `path`, `warnings` |
| `plugin.uninstall` | build | `id`, `user_dir` (optional) | `id`, `removed` |
| `plugin.update` | build | `id`, `path`, `user_dir` (optional) | `id`, `version`, `publisher`, `package_hash`, `path`, `warnings` |

`path` is the package directory (the folder that holds `regia-plugin.toml`). `id` is the
extension id. `user_dir` is the user directory that holds `extensions/` and
`installed-addons.toml`. An empty `user_dir` is `F0002`.

## Error codes

| Code | JSON-RPC | When |
|---|---|---|
| `addon_already_installed` | -32602 | `plugin.install` found the id recorded, or the destination directory already exists. |
| `addon_not_installed` | -32001 | `plugin.uninstall` or `plugin.update` did not find the id in the record. |
| `addon_id_mismatch` | -32602 | `plugin.update`: the package id is not the `id` that was asked for. |
| `addon_check_failed` | -32602 | The check reported a blocking error (missing dependency, bad capability, layer violation). |
| `addon_archive` | -32602 | `plugin.install` or `plugin.update` was given an archive. The CLI accepts the archive. |
| `manifest_invalid` | -32602 | The manifest or the installed-add-ons record does not parse. |
| `manifest_too_new` | -32602 | `format_version` or the record `format` is newer than this build reads. |
| `path_escape` | -32602 | A path leaves the package, or the package contains a symlink. |
| `io_failed` | -32603 | A file could not be read or written. |
| `tool_version_range` | -32600 | `editor.tool_launch`: the editor is outside `[requires] regia` or the package `[engine]` window. |

`engine_incompatible` does not block install. A hash change is a warning, not an error code.

<!-- example-calls (ADR-12468) -->
## Example calls

```json
plugin.install {"path": "/tmp/sample_pack", "user_dir": "/tmp/user"}
plugin.uninstall {"id": "sample_pack", "user_dir": "/tmp/user"}
plugin.update {"id": "sample_pack", "path": "/tmp/sample_pack", "user_dir": "/tmp/user"}
```
