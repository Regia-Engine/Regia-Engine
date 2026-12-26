# Hair grooms (agents)

Strand-based hair and fur grooms are stored in `.groom.ron` v1 (`groom` in `check-formats`,
[`docs/formats/groom.md`](../../docs/formats/groom.md), ADR-15803). The shared glTF guide-curve
reader (`regia_asset_pipeline::guide_curves`) imports guide curves from `.glb` / `.gltf` line
primitives or combined mesh + guide-node files, binds roots to skinned mesh triangles, and feeds
both hair grooms and feather-card generation. The `agent.guide` topic is `hair-groom`.

## Format and cooked form

A `.groom.ron` v1 file stores:

- **Guide curves** (`guides`): root-to-tip 3D control `points` (2..=256 per guide, up to 65,536
  guides / 524,288 points), per-point `widths` (diameters in meters), optional logical `group`, and
  optional `root_binding` (`triangle_id`, `barycentric: [w0, w1, w2]`, `submesh`).
- **Interpolation** (`interpolation`): `strands_per_guide` (`1..=256`), `clumping` (`0..=1`),
  deterministic `seed`, and `root_radius_m` (`0..=1` m).
- **Shading** (`shading`): physically based fiber parameters `melanin` (`0..=1`), `red_melanin`
  (`0..=1`), `roughness` (`0.01..=1`), `azimuthal_roughness` (`0.01..=1`), `cuticle_tilt`
  (`-0.5..=0.5` rad), `per_strand_variation` (`0..=1`), plus linear `root_color` and `tip_color`
  multipliers (`0..=4` per channel, matching `HairFactors`).

Runtime GPU and dynamics arrays are **derived at load** (`regia_asset::groom::GroomDerivedData::from_groom`).
`regia cook` validates `.groom.ron` files under `assets/` and writes canonical RON bytes into the
FCKD entry (`regia_asset::GroomAsset`, importer `groom`).

## glTF guide-curve conventions

The shared reader accepts:

1. Standalone glTF files with `Mode::LineStrip`, `Mode::Lines` (1 µm vertex weld and deterministic
   chain reconstruction), or `Mode::LineLoop` primitives.
2. Combined character + guide glTF files whose guide nodes match the reserved case-sensitive names
   `guides_<group>`, `guide_<name>`, `groom_<group>`, bare `guides`/`groom`, or node extras
   `guide_curves: true` / `guide_group: "<name>"`. Standard mesh cooking skips these nodes, while
   the guide reader extracts their curves and binds each root to the closest triangle of any
   LOD0/untagged triangle mesh in the same file (blending `TEXCOORD_0` and `JOINTS_0`/`WEIGHTS_0`).
3. Per-point width from `_WIDTH` (diameter m), `_RADIUS` (× 2), or a linear arc-length taper
   between `root_width_m` (default `0.001` m) and `tip_width_m` (default `0.0002` m).

## Methods

### `hair.groom_import { source, output?, binding_mesh?, name?, group?, forward?, scale?, ... }`

Heavy, mutating (`assets` permission). Runs through `regia_agent::groom::GroomImportHook`
(installed by the editor and desktop pipeline hosts; builds without the hook answer
`groom_importer_unavailable`).

Imports guide curves from a project-relative `.glb` or `.gltf` `source`, binds roots to any
triangle mesh in the same file, validates all interpolation and shading parameters, and writes
`output` (default `<source_stem>.groom.ron` beside `source`) atomically via temp file + rename.
Pass `dry_run: true` to validate and inspect the summary without writing a file.

```json
{"jsonrpc":"2.0","id":1,"method":"hair.groom_import","params":{"source":"assets/hair/hero.glb","output":"assets/hair/hero.groom.ron","strands_per_guide":16,"melanin":0.6,"red_melanin":0.2,"dry_run":true}}
```

### `hair.groom_get { path, include_guides?, max_guides? }`

Read-only (`read` permission). Available in every build (no pipeline hook required).

Reads and validates a project-relative `.groom.ron` v1 file and returns summary metrics
(`guide_count`, `total_points`, `bound_guide_count`, `total_strands`, length/width stats, `groups`,
`bounds_min`, `bounds_max`), `interpolation`, `shading`, and (when `include_guides: true`) up to
`max_guides` (default 64, max 4096) per-guide summary records.

```json
{"jsonrpc":"2.0","id":2,"method":"hair.groom_get","params":{"path":"assets/hair/hero.groom.ron","include_guides":true,"max_guides":32}}
```

## Error codes

| Code | Method(s) | Meaning |
|---|---|---|
| `groom_bad_path` | `hair.groom_import`, `hair.groom_get` | `binding_mesh` is not a canonical project-relative path. |
| `groom_gltf` | `hair.groom_import` | Source `.glb`/`.gltf` failed header, structure, URI or buffer checks. |
| `groom_importer_unavailable` | `hair.groom_import` | No `GroomImportHook` is installed in this build. |
| `groom_invalid` | `hair.groom_import`, `hair.groom_get` | Validation failed (empty guides, <2 points, mismatched widths, bad barycentrics, or out-of-range parameter). |
| `groom_io` | `hair.groom_import`, `hair.groom_get` | Source glTF or `.groom.ron` file could not be read or written. |
| `groom_no_guides` | `hair.groom_import` | Source glTF contained no usable guide curves matching the options. |
| `groom_parse` | `hair.groom_import`, `hair.groom_get` | File exceeds 32 MiB, is not UTF-8, has invalid RON, or contains an unknown field. |
| `groom_version` | `hair.groom_import`, `hair.groom_get` | `format_version` is 0 or newer than this build supports (`1`). |
| `groom_wrong_extension` | `hair.groom_import`, `hair.groom_get` | `source` is not `.glb`/`.gltf`, or `output`/`path` is not `.groom.ron`. |

## Checks

- `cargo test -p regia_asset --test groom_format`: `.groom.ron` v1 round-trip, migrator baseline,
  validation refusals, closest-triangle root binding, and derived runtime buffers.
- `cargo test -p regia_asset_pipeline --test guide_curves`: shared glTF `LineStrip`/`Lines` reader,
  named guide nodes, skinned mesh binding, combined mesh+guides cooking, and `.groom.ron` project cook.
- `cargo test -p regia_agent --test hair_groom`: `hair.groom_import` and `hair.groom_get` through
  the agent dispatcher, `agent.guide`, and `errors.explain`.
- `cargo test -p regia_agent --test format_corpus` and `--test fuzz_targets`: frozen corpus fixture
  `groom/v1.ron`, fuzz target `groom`, and future-version refusal.

<!-- example-calls -->
## Example calls

```json
hair.groom_import {"source": "assets/hair/hero.glb", "output": "assets/hair/hero.groom.ron", "dry_run": true}
hair.groom_get {"path": "assets/hair/hero.groom.ron", "include_guides": true}
```
