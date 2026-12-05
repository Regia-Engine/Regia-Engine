# `.meta` sidecar (`meta`, v3)

Every source under `assets/` has a `<file>.meta` next to it: its asset id, importer, importer settings,
sub-asset ids and provenance (`docs/specs/12-assets.md` § 1, `docs/specs/23-agent-native.md` § 5). The
loader is `regia_asset::MetaSidecar`; the JSON Schema is [`meta.schema.json`](meta.schema.json) and the
example [`meta.example.ron`](meta.example.ron).

## Versions

| Version | Change | Migration |
|---|---|---|
| 1 | Frozen at M4. | — |
| 2 | The importer setting `lossless_clips` (ADR-7819). | v1 → v2 drops a `lossless_clips` field from `settings` (a v1 glTF importer ignored it, a v1 BVH importer refused it), so the switch is off; every other field keeps its value text and order. `regia upgrade-project --write` rewrites only the version number of a file whose settings never named the key (comments kept). |
| 3 | One v2 → v3 step for two fracture additions: fracture bias and clustering inside `settings` (ADR-10405: optional `bias`, `impact_at`, `clusters`, `spread`) and the glTF importer's `fracture` block's `support_box` and `sites` (ADR-10569; `sites` wins over `bias`/`clusters` when both are named, ADR-10705). | v2 → v3 stamps `format_version`, leaves the ADR-10405 keys as they are, and drops `support_box` and `sites` from a `fracture` block that named them (a v2 glTF importer ignored both), so the cook stays what it was; every other field keeps its value text and order. `regia upgrade-project --write` rewrites only the version number of a file whose block never named them (comments kept). The example below is a version-2 file; the loader stamps it to 3. |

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
