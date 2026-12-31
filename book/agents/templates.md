# Starter content (agents)

The engine ships two starter content packs in `<engine>/starter-content/<id>/`: `core` for 3D
(`docs/specs/61` § 4, ADR-12508) and `core_2d` for 2D (`docs/specs/143` § 7, ADR-15291). The
engine's own generators made every asset in `core`:

- procedural textures and the materials built from them
- the terrain layers
- the primitive meshes

Every asset is CC0-1.0, and its copyright holder is the one named in `ATTRIBUTION.md`. No asset
comes from a third-party pack, scanned data, or an image or mesh generator model.

| Class | Count | What |
|---|---|---|
| `textures` | 69 | 15 material sets (albedo, normal, ORM) and 6 terrain sets (albedo, normal, ORM, height) |
| `materials` | 24 | `*.material.ron` v7: stone, brick, wood, metal, plaster, concrete, fabric, glass, emissive and flat colors |
| `terrain` | 1 | `terrain/core.terrain.layers.ron` v5: soil, grass, rock, sand, gravel and snow |
| `meshes` | 8 | glTF primitives: cube, sphere, capsule, cylinder, plane, stairs, ramp and arch |

### `core_2d`

Every image is 16 px pixel art drawn by `regia_templates::starter::pixelgen`; the sounds and
music come from the seeded synthesizer in `audiogen`, and the font from `fontgen`. The pack is
CC0-1.0 only: any other license in it is `starter_license_rejected`, and so is a missing record.

| Class | What |
|---|---|
| `sprites` | player sheets for side view and 8 directions (`idle`, `run`, `jump`, `fall`, `hurt`, `attack`; 8-direction sheets hold one row per direction, south first, clockwise), `enemy_slime`, `enemy_bat`, `enemy_beetle`, and `pickup_coin`, `pickup_key`, `pickup_heart`, `pickup_chest`, `pickup_flag`, all named in `sprites/sprites.atlas.ron` |
| `tiles` | `tiles/terrain.png` with `tiles/terrain.atlas.ron` and `tiles/terrain.autotile.ron` v2: terrain `grass` (Blob47, two variants of the fill tile) and `stone` (Edge16), plus one-way platform and hazard tiles (spikes, lava, water) |
| `backgrounds` | three 320x180 parallax layers: `parallax_far`, `parallax_mid`, `parallax_near` |
| `props` | `props_small.png` (16x16 cells) and `props_tall.png` (16x32 cells), named in `props/props.atlas.ron` |
| `ui` | `hud_icons.png` (heart, coin, key, timer) and the `frame_pause`, `frame_win` and `frame_lose` nine-slice frames, named in `ui/ui.atlas.ron` |
| `fonts` | `regia_pixel.ttf`, a 5x7 pixel font covering printable ASCII |
| `sfx` | `jump`, `land`, `coin`, `hit`, `hurt`, `death`, `door`, `checkpoint`, `win`, `lose`, `ui_click` (22050 Hz mono WAV) |
| `music` | `loop_bright` and `loop_calm`, each a whole number of sequencer steps so it loops without a seam |

The budget is 8 MB of source and 4 MB cooked. `cargo run -p regia_templates --example
gen_starter_2d` rebuilds the pack and the template media below, byte-identical on every host.

### Template media

The gallery templates share HUD icons, the three frames and the UI font; the 3D templates
(`first_person`, `third_person`, `top_down`, `net_game`) also share nine sounds and a music loop
under `assets/audio/` and five meshes (`key`, `coin`, `door`, `flag`, `enemy`) under
`assets/meshes/`. The files live once under `crates/regia_templates/templates/shared/`, each
template's 512x288 `assets/thumbnail.png` under its own folder, and
`regia_templates::template_binary_files(id)` lists the bytes a template ships. Every media file
under a template's `assets/` folder needs a CC0-1.0 provenance record beside it in the engine
tree; `cargo xtask check-provenance` fails otherwise.

## Pack files

| File | Format | What it holds |
|---|---|---|
| `pack.ron` | `PackManifest` v1 | `id`, `version`, `min_engine`, `budget` (`source_mb`, `cooked_mb`, `per_class`), `classes` (class to asset ids), `locales_covered` |
| `<asset>.provenance.ron` | `Provenance` v1 | `asset`, `origin` (`Generated { generator, seed, params_hash }`, `Authored`, `Assisted { author, process }`, `Imported`), `license`, `attribution_required`, `attribution_text`, `copyright_holder`, `created`, `content_hash` (`b3:<64 hex>` BLAKE3 of the asset bytes) |
| `licenses.ron` | `LicenseManifest` v1 | every provenance record, the full text of each license used, and the asset count per license |
| `ATTRIBUTION.md` | generated text | the credits page `regia_templates::starter::render_attribution` renders from `licenses.ron` |

The license allow list is `CC0-1.0`, `MIT-0` and `OFL-1.1`; `core_2d` allows only `CC0-1.0`.
`Assisted` is for content a person made with tool help; it is credited like `Authored`. A file with a newer
`format_version` than the engine reads is refused as `starter_pack_corrupt`.

## Methods

| Method | Permission | Mutating | Parameters |
|---|---|---|---|
| `starter.verify` | `read` | no | `pack` (optional pack id, default `core`) |
| `content.starter_list` | `read` | no | `pack` (optional pack id, default `core`) |
| `content.starter_credits` | `read` | no | `pack` (optional pack id, default `core`) |

```sh
regia agent call starter.verify '{"pack":"core"}'
regia agent call content.starter_list '{"pack":"core"}'
regia agent call content.starter_credits '{"pack":"core"}'
```

`pack` is a folder name under `<engine>/starter-content/`: lowercase letters, digits and `_`.
The editor looks for the engine folder in this order:

1. `REGIA_ENGINE_DIR`
2. the engine checkout around the editor executable
3. for a debug build, the checkout it was compiled in

`starter.verify` returns `ok`, `pack`, `problems`, `assets`, `cooked_mb`, `source_mb` and
`cooked_mb_by_class`. Each problem is `{ asset, code, detail }`. `ok` is true when there are no
problems. It checks:

- Every asset listed in `pack.ron` exists, has a provenance record for the same asset, and hashes to
  the record's `content_hash`.
- Every license is on the allow list. A license that requires attribution carries an attribution
  text.
- `licenses.ron` holds the same records as the sidecars and the full text of every license used.
  `ATTRIBUTION.md` matches what `licenses.ron` renders.
- The pack's source size stays under `budget.source_mb`. Its estimated cooked size stays under
  `budget.cooked_mb` and under each class's `per_class` budget.
- Every other file in the pack folder has a credit line: it is the provenance record of a listed
  asset, or `pack.ron`, `licenses.ron` or `ATTRIBUTION.md`.

`content.starter_list` returns `pack`, `version`, `classes` (asset count per class), `assets` and
`project_open`. Each asset is `{ id, class, bytes, license, generator, installed }`. `installed`
compares the open project's `assets/starter/<id>` with the pack's copy and is one of:

- `missing`: no project is open, or the project has no copy.
- `installed`: the project's copy matches the pack byte for byte.
- `modified`: the project's copy differs from the pack.

`content.starter_credits` returns `ok`, `pack`, `files`, `lines`, `problems` and `page`. Each line
is `{ file, license, credit }`, with `file` relative to the engine folder. It covers every file of
the pack and, when the engine folder holds `crates/regia_templates/templates/`, every file of the
project templates:

| Files | License | Credit |
|---|---|---|
| a listed pack asset | the license in its provenance record | the copyright holder and the generator and seed, or the author |
| the provenance record of a listed asset | the asset's license | the copyright holder |
| `pack.ron`, `licenses.ron`, `ATTRIBUTION.md` | `CC0-1.0` | the copyright holder |
| template `LICENSE-<id>.txt` | `license text` | the license it holds |
| files under a template `assets/` folder | `CC0-1.0` | the copyright holder |
| template `.rs` files with the `// SPDX-License-Identifier: MIT-0` first line | `MIT-0` | the copyright holder |
| other template files | `MIT-0` | the copyright holder |

Any other file has no credit line and is reported as `starter_credit_missing`. When the engine
folder holds the book, the method also checks
[Starter content credits](../user-guide/starter-credits.md) against the lines, and `page` is
`book/user-guide/starter-credits.md`; otherwise `page` is null. `files` counts the credited and
uncredited files.

Asset IDs must be portable pack-relative paths using `/` separators only. Empty IDs and IDs
containing `.`, `..`, leading or trailing `/`, `//`, `\`, `:`, or NUL bytes are rejected on every
host: `starter.verify` reports `starter_pack_corrupt`, `content.starter_list` reports `bytes: 0`
and `installed: "missing"` without touching the filesystem, and `content.starter_credits` refuses
to read provenance records from them.

## Errors

Refusals are F0002 with `data.reason` and `data.hint`:

| Reason | When |
|---|---|
| `starter_pack_missing` | no engine folder was found, or it has no `starter-content/<pack>/pack.ron` |
| `starter_pack_corrupt` | `pack.ron` does not parse or has an unknown `format_version` |
| `starter_params` | the params are not an object, name a key other than `pack`, or `pack` is not a lowercase pack id |

These codes appear in `problems`:

| Code | When |
|---|---|
| `starter_license_rejected` | a record is missing or unreadable, its license is off the allow list (CC0-1.0 only in `core_2d`), it requires attribution but has no attribution text, or `licenses.ron` is unreadable, holds other records, miscounts them or lacks a license's text |
| `starter_pack_corrupt` | an asset is missing or listed twice, its hash differs from its record, a record names another asset, an asset id leaves the pack folder, or `ATTRIBUTION.md` is missing or differs from what `licenses.ron` renders |
| `starter_budget_exceeded` | the source, cooked or a per-class budget is exceeded |
| `starter_credit_missing` | a file has no credit line: a file in the pack folder that is not a listed asset, its provenance record or a pack record file; a listed asset whose record does not read (`content.starter_credits` only); a template `.rs` file without the MIT-0 SPDX first line; or a file with no row on the credits page |
| `starter_credit_mismatch` | the credits page names another license or credit for a file (`content.starter_credits`) |
| `starter_credit_stale` | the credits page has a row for a file that has no credit line (`content.starter_credits`) |

## Regenerating the pack

`cargo run -p regia_templates --example gen_starter_core` rebuilds `starter-content/core/` from
the generators. Each generator is seeded, so the output is byte-identical on every run and every
host. `cargo test -p regia_templates --test starter_pack` holds that, along with the verify
rules above.

After a pack or template file is added, removed or relicensed, rewrite the credits page with
`REGIA_UPDATE_STARTER_CREDITS=1 cargo test -p regia_templates --test starter_credits`. Without the
variable, that test fails while the page is out of date.
