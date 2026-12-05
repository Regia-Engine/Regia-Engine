# `.data.ron` (custom data asset, format v1)

One value of a game's (or the engine's) reflected Rust type, declared with `#[derive(Asset)]` (ADR-7232,
`regia_asset::data_asset`, spec `docs/specs/10-core.md` § 2.4 and `docs/specs/14-scene-and-framework.md` Part C). The
value's fields are the type's, so only the envelope is a Regia Engine format. The runtime, the cook and the editor's
Data Asset panel (spec 19 § 2, `book/agents/editor-creators.md`) all read and write this one envelope through
`regia_asset::data_asset` (ADR-7257).

```ron
DataAsset(
    format_version: 1,
    type: "my_game::WeaponStats",   // the type's full path, registered as a data asset
    value: (
        name: "rifle",
        damage: 34,
        range_m: 120.5,
    ),
)
```

- `type` must be registered with `App::register_data_asset::<T>()` or carry `#[reflect(Asset)]` (`ReflectAsset` type
  data); anything else is `data_asset_unknown_type` at load. The editor's New ▸ Data asset menu and
  `editor.data_asset_types` list exactly these types.
- `value` follows the reflected RON rules (spec 10 § 2.3): missing fields take the type's defaults, unknown fields are
  warnings (logged, and in `DataAssetFile::warnings`). A value of the wrong shape is `data_asset_value`.
- `DataAssetFile::to_ron` writes the canonical form above (four-space indent, LF newlines); the editor saves with it.

The cook (importer `data_asset`) checks the envelope only (version, a non-empty `type`, a RON `value`) and stores the
text in the current envelope (CRLF turned into LF) in a cooked file of type `regia_asset::DataAsset`; the asset
registry tags it `kind: data_asset` and `type: <type path>`. A game loads it with
`DataAssets::load_path(&mut server, path, &registry)` and reads it with `get::<T>(id)`.

Hot reload (dev runs and play in editor): the live cooker re-cooks a saved `.data.ron`; `data_asset_hot_reload_system`
decodes it again, replaces the value under the same id (`DataAssets::generation` moves) and sends
`DataAssetReloaded`. A file that no longer decodes keeps the previous value; the error is in
`DataAssets::last_error(id)` and in `assets.watch_status`. A broken envelope already fails the cook, so nothing is
reloaded.

## Versions

- **v1** (current): the envelope above.
- **v0**: the envelope the editor wrote before the formats were unified (ADR-7234), an unnamed record whose own
  `format_version` field says 1:

  ```ron
  (
      format_version: 1,
      type_path: "my_game::waves::WaveSpec",
      value: (
          count: 12,
      ),
  )
  ```

  It still loads: `DataAssetFile::parse` and `DataAssetFile::header` read it through `upgrade_editor_envelope`
  (the value's text is kept; for these files only, an unambiguous short type name is resolved), the cook stores it
  migrated, and the editor opens it marked dirty so Save writes v1. `regia upgrade-project` reports it as `v0 -> v1`
  and `--write` rewrites it (`data_asset_version` / `upgrade_editor_envelope`).

A newer `format_version` is refused (`data_asset_version`). Registered in `cargo xtask check-formats` (`data-asset`,
migration source v0) and `regia upgrade-project` (`data-asset`). Fuzzed by the `data-asset` target; the editor's
`mutated_data_asset_text_never_panics` mutates both envelopes.

## Errors

`DataAssetError::code`:

| Code | Meaning |
|---|---|
| `data_asset_parse` | The text is neither envelope, or `type` is empty. |
| `data_asset_version` | `format_version` is newer than this build (or a v0 envelope's is not 1). |
| `data_asset_unknown_type` | `type` is not a registered data asset type. |
| `data_asset_value` | The value does not decode as the type. |
| `data_asset_write` | The value is not a registered data asset type, or does not serialize. |
| `data_asset_load` | The asset server has no such cooked asset, or it is not a data asset. |
