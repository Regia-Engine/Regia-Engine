# Upgrade notes

<!-- index: regia upgrade-project -->

The weekly releases follow v0.9.1 and are tagged by date; the first is `2026.12.31`. Run `regia upgrade-project --write` once: 14 project formats move one step and need no other edits. Then cook again, and rebuild clients and servers together. [Upgrading from v0.9.1 to the weekly releases](../../docs/guide/upgrade-weekly.md) lists every format step, every public API change by crate with old and new code, and the behavior that changed.

The same releases replace every third-party physics type in the public API of `regia_physics` and `regia_framework` with Regia-owned handles, descriptors, snapshots and `Vec3`/`Quat` math (ADR-16908). The change moves no content format. See [Physics typed API migration](physics-typed-api-migration.md), [Deprecations](../../docs/deprecations.md) and [the release notes](../../docs/releases/v0.9-v096-phys-typed-api.md#upgrade).

v0.9.1 folds optional placed effect-input overrides into scene format v16, which is already one step past the v0.8.1 scene v15 (ADR-15125, ADR-7724). A v15 level, and a v16 level with no `LevelEffectInputs` resource, loads with no overrides. `regia upgrade-project` resaves `.level.ron` and `.prefab.ron` and does not invent overrides. A placed override now marks the level dirty until that level is saved. See [the release notes](../../docs/releases/v0.1.28-rv2-v09-edui-184-effect-parameters-fin.md#upgrade).

v0.9.0 opens the 0.9 line. Run `regia upgrade-project --write` once: eleven content formats move one step
(each with a migrator) and twelve new formats start at version 1; `motiondb-cooked` 4 needs a re-cook. Regia
Physics is opt-in (`regia_physics/phys_v2`); rapier stays the default. See
[v0.9.0](../../docs/releases/v0.9.0.md#upgrade).

v0.8.3 keeps the 0.8 release line and changes no content format: no project changes are needed. It updates `serde_json` from `=1.0.151` to `=1.0.157` for `RUSTSEC-2026-0649` and `RUSTSEC-2026-0650` (downstream workspaces sharing the ADR-8194 pin align to `=1.0.157` with `alloc`, `float_roundtrip`, and `raw_value`). See
[v0.8.3](../../docs/releases/v0.8.3.md#upgrade).

v0.8.2 keeps the 0.8 release line and changes no content format: no project changes are needed. See
[v0.8.2](../../docs/releases/v0.8.2.md#upgrade).

v0.8.1 keeps the 0.8 release line. Run `regia upgrade-project` to preview the updates to
`hub.toml` (v4), source-lint policies (v2) and cooked models (v2). Re-cook from source to populate
the new model node table. The patch also recognizes `.blob.ron` descriptors for opaque chunk
entries. See [v0.8.1 host and content upgrades](../../docs/releases/v0.8.1.md#upgrade).

v0.8.0 moves 20 frozen content formats one version step each and adds 12 new formats
(`docs/releases/v0.8.0.md`, Upgrade). Every step has a migrator, so `regia upgrade-project --write`
rewrites a v0.7.x project in one run; the step-by-step list, the formats and the cooked files to
rebuild are in the v0.8 upgrade guide, `docs/guide/upgrade-v08.md`. `hub.toml` is
format 3 (the v0.7.1/v0.7.2 format 2 plus the ceiling keys). The net wire is version 7: a v0.7.x
client cannot join a v0.8 server. On Windows, a project an earlier `regia new` wrote with a
`//?/C:/...` engine path does not build ("invalid path url"): run
`regia upgrade-project --engine path:<engine checkout> --write` in it once. When you move a project
onto this checkout, use `regia upgrade-project`, below.

The format rules, the migrator registry and a worked field addition are
[Changing a content format](../changing-a-content-format.md). The generated format table is
[Formats](../reference/formats.md).

## See what would change

From the project directory, a dry run lists files and does not write:

```console
$ regia upgrade-project
```

Each line is a content file and its version. Current files are listed as current. Files on an
older version are listed as needing a rewrite. The command does not modify the project.

## Write the migration

```console
$ regia upgrade-project --write
```

`--write` rewrites files that are on an older version and keeps a `<file>.bak` of each original
([`regia upgrade-project`](../reference/cli.md)). It is two-phase (ADR-8811). Every file and
level directory is migrated first (files in memory, level directories in a staged copy). If any
migrator fails, nothing in the project changes, no staged file and no `.bak` is left, and the
command exits non-zero and lists every error. Only then are the new files staged next to the
sources, the backups written, and the names swapped into place.

A run that is killed during the swap can leave a staging directory whose name is a dot, the
file name, a dot, the process id, and `.stage`. The upgrade plan and the cook do not read it
as a second copy of the level. The next dry run lists it (`--write` would remove it). The next
`--write` removes it and prints a note (ADR-8861).

Loaders still accept an older version and migrate it in memory when the file was not rewritten.
A newer version than the engine knows is rejected with an error that tells you to upgrade the
engine. A release moves each frozen format at most one version step (ADR-7724). A format shape
change needs a version bump, a migrator from the previous version, a corpus fixture of the old
bytes, a row in this command's registry, and `cargo xtask check-formats --update`. The USDA
file from `regia export usda` is not a content format and is not migrated.
See [Upgrading content](../fundamentals/assets.md#upgrading-content) and
[Content formats](../how-to/create/content-formats.md).

## After a pin change

`--engine SRC` moves the project's engine dependencies to `path:<dir>`, `git:<url>#<tag>`, or
`registry:<name>[@<version>]`. `SRC` has to name this engine's version. Run the dry run, read
the list, then `--write`. Cook again before you package.
[Adopting features](../user-guide/adopting-features.md) is the checklist around that pin bump.

## Finished check

A second `regia upgrade-project` with no `--write` lists every file as current, and the project
still builds with `regia run` or `cargo build -p <launcher>`.
