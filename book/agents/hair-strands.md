# Hair strands

Attach a project-relative groom to a hair card mesh. The mesh supplies its transform
and its distant silhouette. Configure its fallback material with `render.hair_set`.
Desktop uses fibers up close. Android, iOS and web use the authored cards and fur shells.

| Method | Parameters | Result |
|---|---|---|
| `render.hair_strands_set` | `entity`, `path` (project-relative `.groom.ron`, or `null` to detach) | `{entity, enabled, strands}` |
| `render.hair_strands_get` | `entity` | `{entity, enabled, strands}` |

`enabled` reports whether the mesh has a groom attached, including on a card-only
platform. `strands` is the maximum render count for that groom. Read
`FrameRenderer::visible_hair_strands` for the total submitted in the most recent
view. An attachment change affects only the selected mesh instance. An invalid
replacement preserves its previous attachment.

```json
{"method":"render.hair_strands_set","params":{"entity":4294967297,"path":"assets/hair/hero.groom.ron"}}
```

Inspect the same mesh after attaching a groom.

```json
{"method":"render.hair_strands_get","params":{"entity":4294967297}}
```

To return to the card at every distance, pass `"path": null` to the setter.
Missing entities return `F0003`. Invalid parameters
or escaping paths return `F0002`. Groom errors include `groom_wrong_extension`,
`groom_io`, `groom_parse`, `groom_version`, `groom_bad_path` and `groom_invalid`.
See [hair grooms](hair-groom.md), [hair cards](hair-cards.md) and
[hair dynamics](hair-dynamics.md).
