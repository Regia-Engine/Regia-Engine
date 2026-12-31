# `.groom.ron` — hair groom format v1

Example: `docs/formats/groom.example.groom.ron`. Reader: `regia_asset::groom::GroomAsset::from_ron`.
Importer: `regia_asset_pipeline::guide_curves` (`read_guide_curves_from_path`, `import_groom_from_gltf_path`).
Cooker: `regia_asset_pipeline::cook` (importer `groom`, type path `regia_asset::GroomAsset`).
Agent guide: `book/agents/hair-groom.md`. Decision: ADR-15803.

## Purpose

A `.groom.ron` file stores strand-based hair or fur geometry and look parameters as a versioned,
deterministic content asset:

- authored root-to-tip **guide curves** (`points`, per-point `widths`), optionally grouped (`group`);
- **root bindings** anchoring each guide's root (`points[0]`) to a skinned mesh triangle
  (`triangle_id`, `barycentric`, `submesh`);
- **interpolation settings** controlling procedural strand generation around each guide
  (`strands_per_guide`, `clumping`, `seed`, `root_radius_m`);
- **per-groom fiber shading parameters** (`melanin`, `red_melanin`, `roughness`,
  `azimuthal_roughness`, `cuticle_tilt`, `per_strand_variation`) plus linear `root_color` and
  `tip_color` multipliers consistent with `HairFactors` card shading.

Runtime GPU and dynamics buffers are **derived at load** (`GroomDerivedData::from_groom`, ADR-15803);
there is no second frozen binary cooked format family. `regia cook` validates every `.groom.ron`
under `assets/` and stores its canonical RON bytes in the cooked FCKD entry (`regia_asset::GroomAsset`)
so packaged builds (desktop and mobile paks) load grooms without loose files.

## File shape

A UTF-8 RON struct named `<name>.groom.ron` (case-insensitive suffix), at most 32 MiB:

```ron
(
    format_version: 1,
    name: "hero_hair",
    binding_mesh: Some("assets/characters/hero.glb"),
    guides: [
        (
            group: "hair",
            points: [
                (0.0, 1.65, 0.0),
                (0.0, 1.55, -0.04),
                (0.0, 1.4, -0.09),
            ],
            widths: [
                0.0012,
                0.0008,
                0.0003,
            ],
            root_binding: Some((
                triangle_id: 0,
                barycentric: (0.5, 0.25, 0.25),
                submesh: 0,
            )),
        ),
    ],
    interpolation: (
        strands_per_guide: 16,
        clumping: 0.35,
        seed: 1,
        root_radius_m: 0.005,
    ),
    shading: (
        melanin: 0.5,
        red_melanin: 0.15,
        roughness: 0.3,
        azimuthal_roughness: 0.3,
        cuticle_tilt: 0.05,
        per_strand_variation: 0.15,
        root_color: (1.0, 1.0, 1.0),
        tip_color: (1.0, 1.0, 1.0),
    ),
)
```

Unknown fields are refused at every struct level (`#[serde(deny_unknown_fields)]`).

### Top-level fields (`GroomAsset`)

| Field | Type | Default | Rules |
|---|---|---|---|
| `format_version` | `u32` | required | Must be `1`. Peeked before typed parsing; any other version returns `groom_version`. |
| `name` | `String` | `""` | Optional display identifier; must not contain control characters. |
| `binding_mesh` | `Option<String>` | `None` | Canonical project-relative path (`/`-separated, no `..`, `\`, `#`, empty or `.` segments) to the target skinned mesh. |
| `guides` | `Vec<GroomGuideCurve>` | required | `1..=65_536` guide curves; at most `524_288` total control points across the asset. |
| `interpolation` | `GroomInterpolation` | defaults | Strand interpolation parameters. |
| `shading` | `GroomShading` | defaults | Per-groom fiber shading parameters. |

### Guide curve (`GroomGuideCurve`)

| Field | Type | Default | Rules |
|---|---|---|---|
| `group` | `String` | `""` | Optional logical group tag (preserved from `guides_<group>` / `groom_<group>` node names); no control characters. |
| `points` | `Vec<[f32; 3]>` | required | `2..=256` finite points in meters (root at index `0`, tip at `len - 1`); total arc length `>= 1e-6` m. |
| `widths` | `Vec<f32>` | required | Per-point diameters in meters; `widths.len() == points.len()`; each finite and in `(0.0, 1.0]`. |
| `root_binding` | `Option<GroomRootBinding>` | `None` | Optional root binding onto the bound mesh. |

### Root binding (`GroomRootBinding`)

| Field | Type | Default | Rules |
|---|---|---|---|
| `triangle_id` | `u32` | required | Zero-based triangle index within `submesh`. |
| `barycentric` | `[f32; 3]` | required | `[w0, w1, w2]`, each finite in `0.0..=1.0`, `|w0 + w1 + w2 - 1.0| <= 1e-3`. |
| `submesh` | `u32` | `0` | Primitive / submesh index on the bound mesh. |

### Interpolation (`GroomInterpolation`)

| Field | Type | Default | Rules |
|---|---|---|---|
| `strands_per_guide` | `u32` | `16` | `1..=256`. |
| `clumping` | `f32` | `0.35` | `0.0..=1.0`. |
| `seed` | `u64` | `1` | Deterministic PRNG seed. |
| `root_radius_m` | `f32` | `0.005` | `0.0..=1.0` meters. |

### Shading (`GroomShading`)

| Field | Type | Default | Rules |
|---|---|---|---|
| `melanin` | `f32` | `0.5` | Eumelanin concentration (`0.0..=1.0`). |
| `red_melanin` | `f32` | `0.15` | Pheomelanin redness (`0.0..=1.0`). |
| `roughness` | `f32` | `0.3` | Longitudinal roughness (`0.01..=1.0`). |
| `azimuthal_roughness` | `f32` | `0.3` | Azimuthal roughness (`0.01..=1.0`). |
| `cuticle_tilt` | `f32` | `0.05` | Cuticle scale tilt in radians (`-0.5..=0.5`). |
| `per_strand_variation` | `f32` | `0.15` | Seeded per-strand variation (`0.0..=1.0`). |
| `root_color` | `[f32; 3]` | `[1.0, 1.0, 1.0]` | Linear RGB multiplier (`0.0..=4.0` per channel, matches `HairFactors::root_color`). |
| `tip_color` | `[f32; 3]` | `[1.0, 1.0, 1.0]` | Linear RGB multiplier (`0.0..=4.0` per channel, matches `HairFactors::tip_color`). |

## glTF import conventions

The shared guide-curve reader (`regia_asset_pipeline::guide_curves`) accepts:

1. **Line primitives** (`Mode::LineStrip`, `Mode::Lines`, `Mode::LineLoop`) on any node; `Mode::Lines`
   segments are welded at 1 µm and chained deterministically into root-to-tip polylines.
2. **Combined mesh + guide glTFs** using the reserved case-sensitive node prefixes `guides_<group>`,
   `guide_<name>`, `groom_<group>`, bare `guides`/`groom`, or node extras `guide_curves: true` /
   `guide_group: "<name>"`. Standard mesh cooking skips these guide nodes; the guide reader extracts
   their line curves and binds each root to the closest triangle of any LOD0/untagged triangle mesh in
   the same file (applying the same `Forward::Convert` / `scale` and skin bake matrix, and blending
   per-vertex `JOINTS_0`/`WEIGHTS_0` onto the guide root for feather-card reuse).
3. **Per-point width attributes**: `_WIDTH` (scalar `f32` diameter in meters) takes priority, then
   `_RADIUS` (scalar `f32` radius in meters, doubled), then a linear arc-length taper from
   `default_root_width_m` (1 mm) to `default_tip_width_m` (0.2 mm).

## Error codes

| Code | Meaning |
|---|---|
| `groom_parse` | Exceeds 32 MiB, not UTF-8, malformed RON, missing `format_version`, or unknown field. |
| `groom_version` | `format_version` is 0 or newer than this build supports (`1`). |
| `groom_bad_path` | `binding_mesh` is not a canonical project-relative path. |
| `groom_invalid` | Structural or parameter-range validation failed. |
| `groom_io` | Source glTF or `.groom.ron` could not be read or written. |
| `groom_gltf` | Source `.glb`/`.gltf` failed header, structure, URI or buffer validation. |
| `groom_no_guides` | Source glTF contained no usable guide curves matching the options. |
| `groom_wrong_extension` | `source` is not `.glb`/`.gltf`, or `output`/`path` is not `.groom.ron`. |
| `groom_importer_unavailable` | `hair.groom_import` called in a build without `GroomImportHook` installed. |

## Versions

| Version | Change |
|---|---|
| 1 | First version (format batch 4, ADR-15803). |
