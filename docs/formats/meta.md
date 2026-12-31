# `.meta` sidecar (`meta`, v5)

Every source under `assets/` has a `<file>.meta` next to it: its asset id, importer, importer settings,
sub-asset ids and provenance (`docs/specs/12-assets.md` § 1, `docs/specs/23-agent-native.md` § 5). The
loader is `regia_asset::MetaSidecar`; the JSON Schema is [`meta.schema.json`](meta.schema.json) and the
example [`meta.example.ron`](meta.example.ron).

## Versions

| Version | Change | Migration |
|---|---|---|
| 1 | Frozen at M4. | — |
| 2 | The importer setting `lossless_clips` (ADR-7819). | v1 → v2 drops a `lossless_clips` field from `settings` (a v1 glTF importer ignored it, a v1 BVH importer refused it), so the switch is off; every other field keeps its value text and order. `regia upgrade-project --write` rewrites only the version number of a file whose settings never named the key (comments kept). |
| 3 | One v2 → v3 step for two fracture additions (shipped in v0.8.1): fracture bias and clustering inside `settings` (ADR-10405: optional `bias`, `impact_at`, `clusters`, `spread`) and the glTF importer's `fracture` block's `support_box` and `sites` (ADR-10569; `sites` wins over `bias`/`clusters` when both are named, ADR-10705). | v2 → v3 stamps `format_version`, leaves the ADR-10405 keys as they are, and drops `support_box` and `sites` from a `fracture` block that named them (a v2 glTF importer ignored both), so the cook stays what it was. |
| 4 | Shipped in v0.9.1: the per-clip `lossless_clip_names` list (ADR-13933, ADR-13956) and `BvhRetarget.setup: Option<String>`, a project-relative `.retarget.ron` path inside BVH settings (ADR-14068). The BVH cook bakes the retargeted clip under the setup file (ADR-16675). | v3 → v4 drops `lossless_clip_names` from a v3 file (a v3 importer ignored it), so an upgraded file keeps the cook it had. A v4 file keeps it. Every other field keeps its value text and order. `regia upgrade-project --write` rewrites only the version number of a file whose settings never named the dropped key (comments kept). |
| 5 | Static-mesh `attach_points` (ADR-13598, ADR-16599). | v4 → v5 drops `attach_points` from a v4 file (a v4 importer ignored the key), so an upgraded file keeps the empty attachment list and the cook it had. A v5 file keeps them. Every other field keeps its value text and order, and `regia upgrade-project --write` rewrites only the version number of a file whose settings never named the key. |

A file with a newer `format_version` is refused with `unsupported meta format version`.

## `lossless_clips`

```ron
(
    format_version: 2,
    id: "67e55044-10b1-426f-9247-bb680e5fe0c8",
    importer: "gltf",
    settings: "(lossless_clips: true)",
)
```

`lossless_clips: true` keeps every animation clip the source produces lossless at cook: each clip (and a
BVH's retargeted copy) is a `cooked-clip` v3 payload with a `Raw` body, bit-exact to the clip the importer
decoded. Off (the default, or `false`) the clip's joint tracks are compressed (ADR-7227,
`docs/specs/17-animation.md` § 1). The glTF, FBX, USD and BVH importers read it; a folder rule in
`config/import_rules.ron` can set it for many sources. Import-time key reduction (the BVH importer's
`rotation_tolerance_degrees` and `translation_tolerance`) still runs: set those to 0 as well to keep every
authored key. A value other than `true` or `false` is a malformed setting, handled as each importer handles one (BVH: a cook error; glTF, FBX and USD: a warning and the default settings, so the clips compress). Flipping the switch recooks the
source on the next incremental cook; a source that leaves it off keeps its cache key.

## `lossless_clip_names`

```ron
(
    format_version: 4,
    id: "67e55044-10b1-426f-9247-bb680e5fe0c8",
    importer: "gltf",
    settings: "(lossless_clip_names: [\"take\"])",
)
```

When the key is present, each named clip cooks lossless even if `lossless_clips` is false, and the BVH importer
skips key reduction for that clip (its rotation and translation tolerances are treated as 0, which still drops
keys that sit on the line between their neighbors). A missing key keeps the source-wide bool and still runs key
reduction. The source-wide bool still cooks every clip lossless and does not skip reduction. An empty name, or a
value that is not a list of strings, is a malformed setting. A v2 file that named the key upgrades without it.

## `fracture`: box supports and the site choice (v3)

```ron
(
    format_version: 3,
    id: "67e55044-10b1-426f-9247-bb680e5fe0c8",
    importer: "gltf",
    settings: "(fracture: Some((chunks: 12, seed: 5, support_box: Some((min: (0.3, -1.0, -1.0), max: (1.0, 1.0, 1.0))), sites: Some(impact(at: (0.5, 0.0, 0.0), bias: 2.0)))))",
)
```

`support_box` (asset space) makes every chunk whose bounds touch the box (on all three axes) a support, the
Fracture panel's box pick as a rule a re-cook keeps. It names the supports alone: together with `support_below_y`
or `free: true` the cook fails with `fracture_meta_support_conflict`, and a box with a non-finite corner or
`min > max` on an axis with `fracture_meta_support_box`. `sites` picks how the Voronoi sites are made:
`explicit([(x, y, z), ...])` (the mesh's space; `chunks` is ignored), `impact(at: (x, y, z), bias: 0.0 | 1.0 | 2.0)`
or `clusters(clusters: N, spread: F)`, each with the block's `chunks` and `seed`; absent is the seeded
best-candidate default. Both are omitted when unset, so a block without them keeps its text and its cook cache key.

## Terrain `georeference` (v3, spec 137)

A terrain layer sidecar may carry
`settings: "(georeference:(latitude_deg:45.0,longitude_deg:-73.0,altitude_m:20.0))"`.
This WGS84 ellipsoidal anchor identifies the center of an already-generated local
meter-spaced terrain; it does not request sample reordering on reimport.
The setting is validated and included in the terrain settings hash. An absent
anchor keeps the previous cache key. The key is additive: earlier releases read no
terrain sidecar settings, the v2→v3 step leaves settings text unchanged, and the v3
schema fingerprint does not include it (like the other per-importer keys no migration
rewrites). Settings text that does not parse as a RON object carries no anchor; a present
`georeference` value with bad fields or out-of-range coordinates fails the cook. No
additional version step is added.

## Static mesh `attach_points` (v5, ADR-16599)

```ron
(
    format_version: 5,
    id: "67e55044-10b1-426f-9247-bb680e5fe0c8",
    importer: "gltf",
    settings: "(forward: Convert, attach_points: [(name: \"muzzle\", position: (0.0, 0.25, -1.2), rotation: (0.0, 0.0, 0.0, 1.0))])",
)
```

`attach_points` stores named mesh-space attachment points on static meshes (`gltf`, `fbx`, `obj`,
`ply`, `stl`, `usd`): each entry carries a unique non-empty `name` (up to 256 bytes, no leading or
trailing whitespace or control characters), finite `position: (x, y, z)` in meters, and unit
finite quaternion `rotation: (x, y, z, w)` (default identity `(0.0, 0.0, 0.0, 1.0)`), capped at
1,024 entries per mesh. Absent means empty (and removing the last entry omits the key so the
cache key matches a mesh without attachment points).

During cook (`gltf_import`, including converted FBX/OBJ/PLY/STL/USD sources), validated
`attach_points` merge into the cooked `prefab/sockets` (`regia_asset::PrefabSocketSet`) sub-asset.
Malformed entries, duplicate names, or non-unit/non-finite transforms fail validation and cook.
v1–v4 `.meta` files drop `attach_points` when migrating to v5 while preserving every unrelated
setting. Import presets and **Apply to all** treat `attach_points` as per-file metadata (never
copied into shared presets and preserved when a preset is applied or a mesh is re-imported).

## `bone_naming` (importer setting, ADR-16886)

The settings of a `gltf`, `fbx` or `obj` source may name the naming convention of its skeletons:

```ron
settings: "(bone_naming: \"snake_side_suffix\")",
```

The ids are `auto`, `namespaced_camel`, `snake_side_suffix`, `spaced_side_letter` and `side_prefix_snake`
(spec 85 § 2.5). `auto` is the default and means the convention is detected from the joint names.

- The retargeting panel maps the rig with the named convention.
- `contact_curves` with an empty `feet` list finds the feet with it.
- An id outside the list fails the cook with `bone_naming_unknown`.

The key is additive, so the `.meta` version does not change. A sidecar without the key, or with `auto`, loads and saves
with the same bytes and keeps its cook cache key. The BVH importer has no such key: the retargeting panel detects the
convention of a `.bvh` rig, and its picker can name one.
