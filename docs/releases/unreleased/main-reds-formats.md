# v0.9: format steps for the next release (`post-volume` v4, `input-overrides` v4, `regiabundle` v1, `material` v9)

Gives every changed format one version step past v0.9.1, a migrator and a frozen corpus file (ADR-16927).

## New

- `.regiabundle` version 1 is a checked format: `docs/formats/regiabundle.md`, a corpus file, and the public functions
  `regia_handoff::regiabundle_schema_fingerprint` and `regia_handoff::regiabundle_migration_sources`.
- Fuzz target `net.handoff_route` for the host handoff roster (`fuzz.run`, `fuzz.targets`).

## Changed

- `input_overrides.ron` is written at version 4. The raw joystick sources and the mouse-wheel sources share that version.
- `PostOverrides::tonemap` value `None` (the identity tone curve) belongs to post volume version 4.
- The starter materials are stored at version 9. Their look does not change.

## Fixed

- The material example, JSON schema and guides give `real_size_mm`, `card_maps` and `mesh_blend_px` as version 9, and
  `specular` and `sheen` as version 8. `docs/formats/material-v8.example.ron` is now `material-v9.example.ron`; the old
  file was refused by the loader.
- Restoring a damaged physics world snapshot whose contact flags contradict the contact's touching state is refused.
  Before, the restore accepted it and the next step could panic.

## Upgrade

- An `input_overrides.ron` or input profile saved as version 5 by a development build is refused as newer. The
  game renames `input_overrides.ron` to `input_overrides.ron.bad-<n>` and starts with the default bindings. Set them
  again, or change `format_version` to 4 in the renamed file and put it back: the content is the same. No released
  version wrote version 5.
- Files from v0.9.1 load unchanged. `regia upgrade-project --write` rewrites them at the current versions.

## Known issues

- None.
