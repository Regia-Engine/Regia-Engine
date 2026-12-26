# Add-on manager, tool dock tabs and start-on-open (ADR-15350)

Out-of-process add-ons share the **Extensions** panel with in-process extensions, can open in their own dock tabs, and can be opt-in auto-started per project without trusting manifests stored in the project.

- **Add-on manager (R2):** user-installed packages under `<user dir>/extensions/` appear in the Extensions panel alongside project and engine extensions with enable/disable controls, version and publisher, local Regia version-range checks, and an offline **Update** path from a local directory or archive. There is no marketplace and no network check.
- **Per-tool dock tabs and saved extension tabs (R5):** `Panel::ToolView(id)` renders one tool's view in its own dock tab (opened from the Tools tab, **Window ▸ Tools**, or `editor.tool_view_open`), saved in `editor_layout.ron` as `tool:<id>`. A missing tool renders a "not installed" stub with Refresh and Open Extensions buttons. `Panel::ExtensionPanel` tabs are saved in `editor_layout.ron` as `ext:<id>` and keep their dock slot across restarts.
- **Start on project open (R6):** `Regia.toml [extensions] start_on_open = [...]` lists add-on or tool ids to launch when the project opens. Only installed (user-level or packaged) add-ons start; manifests stored in `<project>/.regia/tools/` are always refused, and safe mode skips every entry.

## Methods

### `editor.addon_list`

Permission: `read`. Lists every discovered extension and user-installed add-on with its version, publisher, local version-check state (`compatible`, `incompatible`, or `unchecked`), enable state, and start-on-open flag.

Parameters:

- `refresh` (boolean, optional): re-read tool manifests before listing.

```text
editor.addon_list { "refresh": true }
```

Result: `{ addons: [{ id, name, version, publisher, licence, description, source, state, enabled, version_check: { status, reason, min_version, max_version }, start_on_open, editor_tools, path, in_registry, manifest_hash }], engine_version, user_extensions_dir }`.

### `editor.addon_set_enabled`

Permission: `build` (mutating). Enables or disables an extension or user-installed add-on in `Regia.toml [extensions]`.

Parameters:

- `id` (string, required): the extension or add-on id.
- `enabled` (boolean, required): `true` to enable, `false` to disable.

```text
editor.addon_set_enabled { "id": "sample_addon", "enabled": true }
```

Result: `{ id, enabled, restart_required }` (or the `plugin.enable` / `plugin.disable` response when tracked by `ExtensionRegistry`).

### `editor.addon_update`

Permission: `build` (mutating). Runs the offline local update path for an installed user-level add-on under `<user dir>/extensions/<id>`. Network URLs (`http://`, `https://`, `ftp://`, `ssh://`, `git://`, `s3://`) are always refused with `addon_network_disabled`.

Parameters:

- `id` (string, required): the installed add-on id.
- `source` (string, required): local directory path holding the updated package (`regia-plugin.toml` validated before swapping).

```text
editor.addon_update { "id": "sample_addon", "source": "/path/to/sample_addon_v2" }
```

Result: `{ id, old_version, new_version, publisher, version_check, warnings, path }`. Warnings include `publisher_changed` and `hash_changed` when the update changes the package's publisher or manifest hash.

### `editor.tool_view_open`

Permission: `read`. Opens one out-of-process tool's view in its own dock tab (`Panel::ToolView(id)`). Works even when `tool` is not installed, opening the "not installed" stub tab (matching a restored layout referencing an uninstalled tool).

Parameters:

- `tool` (string, required): the tool's manifest id (`[a-z0-9_-]`, 1–64 bytes).

```text
editor.tool_view_open { "tool": "sample-addon" }
```

Result: `{ tool, tab_id, installed, title }`, where `tab_id` is `tool:<tool>`.

### `editor.addon_start_on_open_get`

Permission: `read`. Inspects the open project's `Regia.toml [extensions] start_on_open` allowlist, which installed add-ons are eligible to launch, why any entry was skipped, and whether safe mode is active.

Parameters: none.

```text
editor.addon_start_on_open_get {}
```

Result: `{ configured: [id], eligible: [id], skipped: [{ id, reason }], safe_mode }`. Skip reasons: `safe_mode`, `project_manifest_refused`, `not_installed`, `disabled`, `engine_incompatible`, `manifest_invalid`, `no_editor_tool`, `already_running`.

### `editor.addon_start_on_open_set`

Permission: `build` (mutating). Edits `[extensions] start_on_open = [...]` in `Regia.toml` in place (preserving comments and other keys) and returns the same resolved plan as `editor.addon_start_on_open_get`.

Parameters:

- `ids` (array of strings, required): add-on or tool ids to start when this project opens.

```text
editor.addon_start_on_open_set { "ids": ["sample-addon"] }
```

Result: `{ configured: [id], eligible: [id], skipped: [{ id, reason }], safe_mode }`.

## Layout persistence (`tool:<id>` and `ext:<id>`)

`editor.layout_get`, `editor.layout_save`, and `editor.layout_apply` (`editor_layout.ron` format version 4) persist both tool view tabs and extension panel tabs:

- Tool view tabs save as `tool:<id>` (`Panel::ToolView(id)`). When restored without the tool installed, the tab stays in place and draws the "not installed" stub.
- Extension panel tabs save as `ext:<id>` (`Panel::ExtensionPanel(id, title)`). When restored before the extension registers (or while unloaded), the tab stays in its saved dock slot showing `(this extension is not loaded)`, and updates its title in place once the extension registers.

## Error codes

| Code | Meaning |
|---|---|
| `addon_network_disabled` | `editor.addon_update` received a network URL; updates are strictly offline and local. |
| `addon_not_installed` | The requested add-on id is not installed under `<user dir>/extensions/<id>`. |
| `addon_source_not_found` | The local update source path does not exist or is empty. |
| `addon_id_mismatch` | The update source's `regia-plugin.toml` declares a different `id`. |
| `addon_update_unsupported` | The local update source is an archive file that cannot be unpacked directly in the editor; unpack it or run `regia plugin update`. |
| `addon_project_required` | Enabling/disabling or editing `start_on_open` requires an open project with `Regia.toml`. |
| `engine_incompatible` | The add-on's declared `[engine]` or `[requires] regia` range does not include the running editor version. |
| `manifest_invalid` | `regia-plugin.toml` or `Regia.toml` could not be parsed or failed validation. |
| `manifest_too_new` | The package's `regia-plugin.toml` has a higher `format_version` than this editor reads. |
| `path_escape` | The package directory contains a symlink or path escaping the package root. |
| `io_failed` | Reading or atomically writing files failed. |
