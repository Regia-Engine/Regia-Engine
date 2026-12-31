# Distribution and upgrade (agents)

How a game developer gets a Regia Engine release, pins a project to it and moves the project to the next release
(spec 94, ADR-1852). These are `regia` commands, not protocol methods: each prints one JSON document with `--json`
(schema 1), for an agent or CI that installs an engine, checks a copy or upgrades a project. The running app's
`app.info` reports its engine version as `engine`.

```console
$ regia engine info --project my_game --json          # engine version, line, window; the project's requirement and pin
$ regia engine package --out /srv/releases            # writes /srv/releases/regia-engine-0.2.5/
$ regia engine verify /srv/releases/regia-engine-0.2.5 --json
$ regia new "My Game" --engine-source path:/srv/releases/regia-engine-0.2.5
$ regia upgrade-project --project my_game --engine path:/srv/releases/regia-engine-0.3.0 --json   # dry run
$ regia upgrade-project --project my_game --engine path:/srv/releases/regia-engine-0.3.0 --write
```

Any command whose document has an `error` problem exits non-zero after printing it, so `regia engine verify DIR &&
…` stops.

## Version policy

A version is `MAJOR.MINOR.PATCH`. Its **line** is `0.MINOR` before 1.0 and `MAJOR` after (Cargo's caret rule, so a
git or registry pin resolves the same way). A project names the line it targets in `Regia.toml`:

```toml
[project]
engine = "0.2"      # or "0.2.5": that line, at least that patch
```

| Requirement vs this engine | `status` | `upgrade-project` |
|---|---|---|
| same line, engine at least the required version | `current` | runs the migrators |
| older line, inside the window | `upgrade_needed` | `--write` stamps this engine's line |
| no `engine` key | `unpinned` | as `upgrade_needed` from the oldest line |
| older than the window (`oldest_upgradable_line`, today `0.1`) | `upgrade_unsupported` | refuses; upgrade with an older engine first |
| newer line, or a newer patch of this line | `engine_too_old` | refuses; never downgrades |

Patch releases may add a content-format version with its migrator: run `regia upgrade-project --write` after every
engine update (it is a no-op when nothing changed). Read the release notes of every line in `lines_crossed`
(`release_notes` lists their files): they name every host-visible API change. `release_notes` also lists the date-named
note of every weekly between the project's engine and this one, also when both are on one line. The project's engine is
the git tag it pins, else its `engine` requirement. A weekly's version is the one its note states; a note that states
none is listed only for a project that pins a date tag. The notes are read from the engine checkout `regia` runs from;
without one, only the note of the running weekly is listed.

Run `upgrade-project` with the `regia` of the engine you upgrade **to**: its migrators are the new ones. Build it from
the release: `cargo install --path regia-engine-<version>/crates/regia_cli`.

## Engine sources

| Form | Written into each engine dependency |
|---|---|
| `path:/abs/regia-engine-0.2.5` (a release or a checkout) | `path = "/abs/regia-engine-0.2.5/crates/<crate>"` |
| `path:vendor/regia-engine-0.2.5` (a copy inside the project) | `path = "../vendor/…/crates/<crate>"`, relative to each manifest |
| `git:https://host/regia.git#v0.2.5` | `git = "…", tag = "v0.2.5"` |
| `git:https://host/regia.git#2026.12.24` (a weekly) | `git = "…", tag = "2026.12.24"` |
| `registry:studio@0.2.5` (`@version` defaults to this engine) | `version = "=0.2.5", registry = "studio"` |

A weekly is tagged by date only, so `regia new` and the editor pin the tag their own build was released with
(ADR-16875); `regia --version` shows it in parentheses. A date names no version: `upgrade-project` accepts the date tag
of the weekly whose `regia` runs it, refuses the date tag of another weekly (`engine_source_version_mismatch`), and
only warns when this `regia` was built without a tag and so cannot tell (`engine_tag_unverified`).

Engine dependencies are the keys `regia` and `regia_*` (except packages the project defines itself, such as a game
called `regia_arena`) in any `*dependencies` table, including
`[workspace.dependencies]` and `[target.'…'.dependencies]`, written as one-line inline tables. Only the source keys
change (`path`, `git`, `tag`, `branch`, `rev`, `version`, `registry`); `optional`, `features`, `default-features`, the
order of the rest and a trailing comment stay. `regia = { workspace = true }` lines are left alone (the workspace
table carries the source). Directories that hold an engine (a `regia-engine.release.ron` or a
`crates/regia/Cargo.toml`), `target/` and `.git*` are never read or rewritten, and `upgrade-project` does not scan
them for content files either.

### Upgrading without `--engine`

After an upgrade the content, `Regia.toml` and the Cargo files name one engine (ADR-17811). For a project that pins the
engine by git, `upgrade-project` without `--engine`, and **Upgrade and open** in the editor, do this:

| The engine lines name | What happens |
|---|---|
| the tag this `regia` was released with, or `v<its version>` | they stay; missing root patch lines are added at that tag |
| an older release tag of `https://github.com/Regia-Engine/Regia-Engine` | every engine line and the root patch lines move to this release, with the same URL |
| a branch, a commit, no tag, or a tag that names no release | refused (`engine_pin_unmovable`), nothing written |
| an older tag of another repository (a fork or a mirror) | refused: that repository may not have this release |
| a newer release | refused: use the `regia` of that engine |
| an older tag, and this `regia` was built from source | refused: it has no release tag to move to |

When the lines move to another git tag (`--engine git:` too), `Cargo.lock` loses the packages of the old engine and all
they depend on, with a `.bak`: Cargo would otherwise hold them at versions the new engine refuses. The next build locks
them again; your other dependencies stay as locked.

A refusal ends with the command to run: the same upgrade with an `--engine` source. A path or registry engine is not
moved, only reported (`engine_pin_stale`). `pin.target` and `pin.edits` of the JSON document show the move.

### The root `[patch.crates-io]` table

Cargo applies `[patch]` only from the root manifest of a build, so the engine's own patch table never reaches a game.
Every `regia new` template's root `Cargo.toml` therefore carries the engine's patched copies of `egui`, `egui-wgpu`,
`naga`, `wgpu-hal` and `winit`
(`regia_cli::distribution::ENGINE_PATCHES`, ADR-12561):

```toml
[patch.crates-io]
egui = { path = "/abs/regia-engine-0.8.1/vendor/egui" }
egui-wgpu = { path = "/abs/regia-engine-0.8.1/vendor/egui-wgpu" }
naga = { path = "/abs/regia-engine-0.8.1/vendor/naga" }
wgpu-hal = { path = "/abs/regia-engine-0.8.1/vendor/wgpu-hal" }
winit = { path = "/abs/regia-engine-0.8.1/vendor/winit" }
```

`--engine-source` rewrites those lines with the engine dependencies: a `path:` engine gives `<engine>/vendor/<crate>`
(relative to the manifest, as above), a `git:` engine gives the same `git = "…", tag = "…"` as the dependencies (Cargo
finds the crate by name in the repository), and a `registry:` engine, or a `path:` engine without that `vendor/`
directory, removes the line. Only lines for those crates whose path ends in `vendor/<crate>`, or that name any
git source, are touched: a path patch to a copy of your own elsewhere stays, a git patch to a fork does not.

`upgrade-project --write` adds the table, or its missing lines, to a game's root `Cargo.toml`
that lacks them (ADR-14451). The source is `--engine` when given, else the project's own engine dependencies: a path
engine gets `path = "<engine>/vendor/<crate>"` (relative to the project, and only for a `vendor/` copy that exists),
a git engine gets `git = "…"` with the tag of this engine (another tag may lack some of the copies, and a line for a
crate the tag lacks fails every cargo command), and a registry engine gets nothing and the warning `engine_patch_registry`. Engine dependencies that name more than one source add nothing. A
crate the table already patches, from any source (a fork) or under another name (`package = "naga"`), keeps its line. The plan entry is `engine_patch_table`.

Without the table a native build of the game stops in `regia_render`'s build script (ADR-14772): the vendored
`wgpu-hal` and `naga` each carry a Cargo `links` key, so the script sees when either came from crates.io, and Cargo
shows a build-script panic even for a git or registry dependency, where it hides warnings. The error starts with
`engine_patch_table_missing`, lists what the game would lose (the DX12 shader disk cache, the Metal and Vulkan backend
fixes, the pipeline observer of packaging capture, the naga ray-query SPIR-V fix), and gives the fix: run
`regia upgrade-project --write`, or paste the table in its path or git form (the git form uses the same tag or rev as
the game's `regia` dependency). wasm32 builds never stop (no wgpu-hal there).

A game that must build on the crates.io copies turns on `regia`'s `upstream-wgpu-hal` feature
(`regia_render/upstream-wgpu-hal`). The build then goes on as before: the DX12 shader disk cache is off
(`dxil_cache_report()` and the agent's `dx12_shader_cache` are null), the vendored backend fixes are missing, and the
renderer logs a warning at device creation. `regia_render::pipeline_cache::WGPU_HAL_SOURCE` and `NAGA_SOURCE`
(`"vendored"` or `"upstream"`) report which copies the build has, and so do the `wgpu_hal` and `naga` fields of
`render.get_capabilities` and `editor.system_info`:

```json
{"method": "render.get_capabilities", "params": {}}
```

answers, among its other fields, `"wgpu_hal": "vendored", "naga": "vendored"`.

`cargo xtask downstream-check [--target T] [--keep]` checks the engine the way a user's game consumes it (ADR-14840).
It runs `regia new` (`--template`, `blank` by default) into a scratch directory outside the checkout, then:

| Step | Passes when |
|---|---|
| `generate` | `regia new` succeeds. A probe binary is added to the game crate (`src/bin/regia_vendored_probe.rs`) whose constant assertion compiles only when `vendored_wgpu_hal()` and `vendored_naga()` are true. |
| `check` | `cargo check -p <game>` succeeds in its own target directory (`cargo xwin check` for a `*-windows-msvc` `--target`). A build on upstream wgpu-hal or naga fails here, also on cross targets, and the line says `vendored_wgpu_hal_missing` or `vendored_naga_missing`. |
| `doctor` | `regia doctor --platform project --json` lists no failed check. |
| `upgrade` | On a copy without the root `[patch.crates-io]` and without the `.cargo/config.toml` `[env]` table, `regia upgrade-project --write` puts both back and `check` passes again. |

A failed run ends with `downstream_check_failed: <steps>`; `downstream_disk_low` when the scratch file system has less
than `--min-free-gib` (20) free, `downstream_engine_invalid` for a `git:` engine. The scratch directory (project, copy
and target) is deleted unless `--keep`. `--seed DIR` starts the target as a reflink copy
of `DIR` (or moves `DIR` in on a file system without reflinks) and moves the target back there at the end, so the
next run is warm. `--regia EXE` picks the `regia` binary
(default: this checkout's debug build, built when missing). `--scratch-games [--mode plain|opt-out|patched|all] [--build]
[--engine git:<url>#<rev>]` builds the three hand-written scratch games instead: without the table cargo must fail
with `engine_patch_table_missing` and the fix, with the opt-out it must build (and with `--build` report both crates
`false`), and with the table it must build (both `true`).

### The root `.cargo/config.toml`

Cargo also reads `.cargo/config.toml` `[env]` only from the directory a build starts in, so the engine's own config
never reaches a game either. Every template's `.cargo/config.toml` ends with the engine's per-target `CXXFLAGS_<target>`
lines (`regia_templates::ENGINE_CXXFLAGS`, ADR-7878; Linux, Windows, Android, macOS, iOS and the iOS Simulator): the C++ crates the engine builds (`astcenc` among them) then
cook the same bytes on every host as the engine. The same file carries the privacy path remaps
(`--remap-path-prefix`, the builder's home directory last, ADR-10370).

`upgrade-project --write` brings a game's root config up to that (ADR-14451). It creates the file when it is missing;
otherwise it keeps every key of the game's and adds only what is missing:

| Plan entry (`kind`) | Added | Left alone |
|---|---|---|
| `cxxflags_env` | the missing `CXXFLAGS_<target>` lines, under the game's `[env]` header or as a new `[env]` table | a `CXXFLAGS_<target>` the game set to another value, in the underscore or the hyphen form (`cc` reads the hyphen form first): kept, and reported as `cxxflags_differs`; a config with a plain `CXXFLAGS`, `TARGET_CXXFLAGS` or `HOST_CXXFLAGS` in `[env]`, which `cc` stops reading for a target once `CXXFLAGS_<target>` is set: `cxxflags_manual` |
| `path_remap` | the template's remap block with this home directory, when the config has no `--remap-path-prefix` | a config with `[build] rustflags` or its own `rustflags` for a target (Cargo would ignore one or the other): `path_remap_manual` |

A legacy `.cargo/config` (no `.toml`, which Cargo reads first) or a config that cannot be read as UTF-8 text or does not parse is not edited
(`cxxflags_manual`, `path_remap_manual`). The root `Cargo.toml` and an existing config get a `.bak`; a second run
changes nothing. Games made with `regia new` already have all of this, and their dependencies build at `opt-level = 2`
in dev builds (`[profile.dev.package."*"]`), which Cargo also reads only from the root manifest.

## Cargo.lock

A project without a lockfile resolves third-party crates to their newest compatible versions, not the ones the
release was tested with (measured on v0.2.5: 64 of 660 packages of a fresh `first_person` project). `regia new`
therefore copies the engine's `Cargo.lock` into the project (from a `path:` source, or from the checkout `regia` was
built from); Cargo keeps those versions and adds the game's own crates. `upgrade-project --write --engine path:DIR`
seeds a project that has no lock, and reports `engine_lock_differs` with a count when the project's lock has drifted
from `DIR/Cargo.lock`; it never overwrites an existing lock (copy it by hand to take the engine's versions; the game's
own dependencies then re-resolve). Git and registry sources carry no local lockfile.

## Release directory

`regia engine package` copies the tracked files of the checkout (`git ls-files`; a walk that skips `.git` and
`target/` outside git) into `<out>/regia-engine-<version>/` and writes `regia-engine.release.ron`:

```ron
(
    format_version: 1,
    version: "0.2.5",
    commit: Some("28fb09309…"),
    rust_version: "1.98",
    crates: ["regia", "regia_2d", …],
    files: [(path: "Cargo.toml", size: 6144, blake3: "9f…"), …],
)
```

Files are sorted by path and carry no timestamps: one tree always gives the same manifest. It refuses a git
checkout with uncommitted changes to tracked files (`--allow-dirty` overrides and writes `commit` as `<sha>-dirty`) and
an existing destination.

## JSON documents (schema 1)

Every document has `schema`, `kind`, `ok` and `problems` (`[{ code, severity, message }]`, severity `error` or
`warning`).

- `regia_engine_info`: `engine { version, snapshot_tag, line, oldest_upgradable_line, release_lines, release }` (`snapshot_tag` is
  the tag this `regia` was released with, `null` in a build from source; `release` is the
  manifest's `{ version, commit }` when this `regia` was built from a release), `project` (`null` outside a project,
  else `{ dir, engine, pin }`; `engine` is `null` for a quick project without `Regia.toml`).
  `project.engine`: `{ requirement, line, status, lines_crossed, release_notes }`. `project.pin`: `{ sources, sites:
  [{ file, line, crate, source }] }`.
- `regia_engine_package`: `dir`, `version`, `commit`, `files`, `bytes`, `crates`.
- `regia_engine_verify`: `dir`, `version`, `commit`, `checked`.
- `regia_upgrade_project`: `write`, `engine { version, snapshot_tag, line }`, `project` (as in info), `pin` (as in info plus
  `target`, the `--engine` source or the release the lines move to, `edits: [{ file, changed_lines }]` and, for a `path:` source, `lock_drift`: the
  count of drifted packages, `null` without a project or engine lock), `stamp` (the line `--write` writes, or
  `null`), `files: [{ path, format, found, current, status }]` (`migrate`, `current`, `newer`), `renames`,
  `build_scripts: [{ path, manifest, status }]`: each game executable crate (`launcher`, `client`, the net game's `server` (ADR-5617) or the quick crate)
  and its Windows build script (ADR-2645): `add` (no `build.rs`; `--write` writes the template's and appends the
  `[build-dependencies]` to `manifest`, with a `.bak`), `dependencies` (the template's script, some build-dependencies
  missing), `update` (an unchanged copy of an earlier engine's script: `--write` replaces it with the current one,
  which also sets the exe's main-thread stack on Windows, ADR-5181), `current`, `user_script` (a `build.rs` of the
  user's or a `build =` key elsewhere: never touched), `manual`
  (the table cannot be extended by a text edit; add `winresource`, `png` and `toml` by hand). A dry
  run describes the plan; `--write` prints the same document after writing. A refusal prints it with `ok: false`
  and writes nothing.
  `root_settings` (ADR-14451, empty outside a game's build root): `{ kind: "engine_patch_table", file: "Cargo.toml",
  status, crates, reason }` (`add`, `current`, `registry`, `skipped` with the `reason`, `manual`), `{ kind:
  "cxxflags_env", file: ".cargo/config.toml", status, keys: [{ key, value, status, found }] }` (block `add`,
  `current` or `manual`; each key `add`, `current` or `cxxflags_differs` with the game's value in `found`) and `{ kind:
  "path_remap", file, status }` (`add`, `current`, `manual`).

## Codes

Lowercase ASCII, digits and `_`; stable.

| Code | Severity | Meaning |
|---|---|---|
| `current`, `upgrade_needed`, `unpinned`, `upgrade_unsupported`, `engine_too_old` | (status) | The policy table above. |
| `engine_too_old` | error | The project needs a newer engine. |
| `upgrade_unsupported` | error | The project is older than the support window. |
| `engine_requirement_invalid` | error | `[project] engine` is not `N.N`, `N.N.N` or `N` (or not a string). |
| `manifest_missing`, `manifest_invalid` | error | No readable `Regia.toml` where one was needed. |
| `engine_source_invalid` | error | `--engine` / `--engine-source` is not one of the forms above. |
| `engine_source_version_mismatch` | error | The `--engine` path, registry version or git tag names another engine than this `regia`. A date tag (`YYYY.MM.DD`, `YYYY.MM.DD.N`) must be the date tag this `regia` was released under. |
| `engine_source_missing` | error | The `--engine` path holds no engine (copy the release there first). |
| `engine_tag_unverified` | warning | The git tag names no engine version, or it is a date tag and this `regia` was built without one (`REGIA_SNAPSHOT_TAG`); it cannot be fetched to check. A tag that names another version is `engine_source_version_mismatch`. |
| `engine_tag_invalid` | error (warning for a tag already in the project) | The git tag starts like a date and is not a valid date tag: `2026.13.40`, `2026.1.2`, `v2026.12.24`. |
| `engine_crate_missing` | error | A path source lacks `crates/<crate>` for a pinned dependency. |
| `engine_pin_unmovable` | error | Without `--engine`: the project pins the engine by git and the lines cannot move to this release ([Upgrading without `--engine`](#upgrading-without---engine)). |
| `engine_dep_layout` | error (warning without `--engine`, unless the engine comes from git) | An engine dependency is a `[dependencies.x]` table, a dotted key or spans lines; the message names `file:line`. |
| `engine_pin_stale` | warning | The pinned source names another engine version than this `regia`, or an older date tag than the one this `regia` was released under. |
| `engine_pin_empty` | warning | `--engine` was given, but the project has no engine dependency. |
| `engine_lock_differs` | warning | The project's `Cargo.lock` locks third-party packages to versions the `--engine` path's lock does not have. |
| `engine_sources_mixed` | warning | Engine crates come from more than one source. |
| `engine_patch_registry` | warning | The engine comes from a registry, which ships no `vendor/` tree: the root `Cargo.toml` gets no `naga`/`wgpu-hal` patch lines and the game builds upstream wgpu-hal. |
| `engine_patch_manual` | warning | The root `[patch.crates-io]` is written as dotted keys or an inline table, or the root `Cargo.toml` does not parse: add the lines by hand. |
| `cxxflags_differs` | warning | The game's `.cargo/config.toml` sets a `CXXFLAGS_<target>` to another value than the engine's; it is kept. |
| `cxxflags_manual`, `path_remap_manual` | warning | The root `.cargo/config.toml` block cannot be added by a text edit (the message says why). |
| `engine_root_invalid` | error | `--engine` for `package` has no `[workspace.package] version`. |
| `release_dirty` | error | The checkout has uncommitted changes to tracked files. |
| `release_exists` | error | The release directory already exists. |
| `release_lock_stale` | error | `package`: the engine's `Cargo.lock` does not match its manifests, so the first build of the release would change it. Run `cargo update --workspace`, commit the lock and package again. |
| `cargo_failed` | error | `package`: `cargo metadata --locked` could not check the lock; the message is cargo's. |
| `release_manifest_missing`, `release_manifest_invalid` | error | No `regia-engine.release.ron`, or it is not a regular file, or it lists a path that is absolute or leaves the release. One that is there but cannot be read (permissions) is `io_error`. |
| `release_format_newer` | error | The manifest's `format_version` is newer than this `regia` reads. |
| `release_file_missing`, `release_file_changed` | error | A listed file is gone, or its size or BLAKE3 differs. |
| `release_file_unreadable` | error | A listed file, or a folder above it, exists but cannot be read (permissions or IO); the message names the error kind. |
| `release_file_link` | error | A symbolic link stands at a listed path, in a folder above one, or anywhere outside `target/` and `.git`. It is not followed. |
| `release_file_extra` | warning | A file outside `target/` and `.git` is not in the manifest. |
| `git_failed`, `io_error` | error | `git` or a file operation failed; the message says which. |
| `checksums_missing` | error | `CHECKSUMS.b3` is not there (`verify_checksums`). |
| `checksums_invalid` | error | A checksum line is not `<64 hex>  <path>`, the path is unsafe, the list is empty or has a duplicate row, or the list file is not regular text. |
| `checksum_path_invalid` | error | `checksum_files` was asked for a path the project path rule rejects. |
| `checksum_file_missing` | error | A listed file is not there. |
| `checksum_mismatch` | error | The hash differs, or the path is not a regular file (a directory, FIFO or device is not read). |
| `checksum_file_link` | error | A symbolic link stands at the listed path or a parent. It is not followed. |
| `checksum_file_unreadable` | error | A listed file, or a folder above it, exists but cannot be read; the message names the error kind. |

## Checking an upgrade across two tags

`cargo xtask two-tag-upgrade --from vA --to vB [--templates all|blank,quick] [--work-dir DIR] [--keep]` runs the
check of spec 94 § 9 for you (ADR-2610). It adds a git worktree per tag under `target/two-tag/`, builds each tag's
`regia` there, packages each tag's engine tree with `regia engine package`, and then, for every template:

1. `regia(vA) new tt_<template> --template <template> --engine-source path:<release A>`;
2. `regia(vB) upgrade-project --project <project> --write --engine path:<release B>`;
3. `cargo check --manifest-path <project>/Cargo.toml` (and the project's `server/` crate when it has one), against
   the new release's crates.

The projects are generated outside any cargo workspace, as a user's project is (ADR-11563): in `<work>/projects`, or,
when that lies inside one (the default work folder does), in `regia-two-tag-<pid>` under the temp folder. The run
prints the folder. If the temp folder is inside a workspace too, the command stops and asks for a `--work-dir`
outside one.

The report has one row per template (`ok` or `FAILED at new|upgrade|check`, with seconds per stage) and the last lines
of the failing command's output. Exit code 1 when any template fails. Both tags must carry spec 94 (`engine package`
exists); it needs no network beyond cargo's registry cache. `--keep` leaves the worktrees and projects for inspection;
without it they are removed. CI runs it weekly over the two newest `v0.*` tags (`nightly.yml`, job `two-tag-upgrade`).

By hand, the same steps are: package both releases, `regia(vA) new T --engine-source path:<release A>`,
`regia(vB) upgrade-project --project T --write --engine path:<release B>`, `cargo check` the project.

Related: [Content formats](../reference/formats.md), [Toolchain doctor (agents)](doctor.md),
[Project structure](../user-guide/project-structure.md).

### Template acceptance and preservation

The distribution compile and upgrade checks use `regia_templates::TEMPLATE_IDS`,
the same six IDs as the existing templates CI job: `blank`, `first_person`,
`third_person`, `top_down`, `quick`, `net_game`. `net-game` is an alias.
A generated blank or quick app accepts `--exit-after-frames N` for a bounded
smoke. The character templates already accept this flag. For `net_game`, build
the dedicated server separately from the default client members.

Run a dry upgrade before `--write`; compare unrelated binary assets/user files
byte for byte and require originals in `.bak` for each changed content file and
manifest. The regression suite includes a cue with a commented version and a
spaced root key, a migrated cue load, and multiline user text in `Regia.toml`.
Reapplying the same pin must leave the project unchanged. `engine_dep_layout`
is a warning for read-only `engine info`; requesting a rewrite still refuses
unsupported dependency tables. Lock drift counts package/version rows, so two
unmatched versions of one crate count twice.

Related CLI documentation correction: `regia bake-gi <scene> --check-volume FILE`
compares a volume. `--check` is a boolean for scene-description export/check;
it does not take a volume path.

A level directory that cannot be inspected (including a mixture of old and
future scene versions) refuses the upgrade before any content or pin writes.
The error starts with `level_dir_unreadable` and names the directory. Use an
engine that supports its newest version; do not delete the directory to make
an upgrade pass. This refusal also leaves unrelated old assets untouched.

Server distribution fails before filtering if a level or prefab in its closure cannot be read. A raw animation graph or montage is retained only when the gameplay pose closure reaches that particular path. `regia import --out` uses exclusively created sibling staging files, so an existing staging symlink cannot redirect the converted bytes into a user file.

### Package source links (v0.5.1)

`regia engine package` refuses source symbolic links with `release_file_link` before hashing
or copying them, including tracked links to files outside the checkout, internal links and
dangling links. Links in a listed file's parent directories and Windows reparse points are refused
too. A source tree without Git is checked by a walk that also refuses links. Replace a link with
the intended regular file before packaging. Source names must follow the verifier's portable
relative-path rule too (`release_manifest_invalid`). This matches the release verifier's regular-file
contract; no link representation or release format version was added (ADR-7871).
