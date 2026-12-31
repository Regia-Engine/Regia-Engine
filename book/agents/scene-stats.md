# Scene statistics (agents)

The editor's **Window → Scene Statistics** window lists what a scene costs, one table per kind of cost:
textures, meshes, lights and entities. Each row shows its own cost, each table header shows the totals, and
clicking a row selects its entities. The two methods below read the same tables and do the same click
(ADR-13396).

## Scope

Every call names a `scope`:

| Scope | Entities measured |
|---|---|
| `all` (default) | Every scene entity (editor-hidden helpers and resources excluded). |
| `level` | Entities of the current level (`LevelMember`). With no level open, none. |
| `selection` | The selected entities that still exist. |

The window keeps its own scope and table: they are view state, not document edits, and never go on the undo
stack.

## What each table measures

| Table | One row per | Cost columns | Order |
|---|---|---|---|
| `textures` | Distinct texture used by a resolved material, scene-assigned material override, or non-overridden model file | `width`, `height`, `format` (GPU texture format), `mips` (actual mip level count), `bytes` (GPU bytes for that format and mip chain, including block-compressed chains, partial mips and 1-mip dynamic textures; shared images, compressed chains, overrides and model maps count once), `slots` (`material/slot` names), `instances` | Heaviest `bytes` first |
| `meshes` | Model file (`MeshSource`) | `triangles` and `vertices` of one copy, `instances`, `triangles_total` (triangles × instances), `materials`, `error` (the file could not be read) | Heaviest `triangles_total` first |
| `lights` | Light entity | `kind` (`directional`, `point`, `spot`, `rect`), `shadows`, `shadow_views` (shadow-map renders per frame: one per cascade for a directional light, six for a point light, one for a spot or rect light, zero without shadows), `intensity`, `reach` (range, none for a directional light) | Most `shadow_views` first |
| `entities` | Entity | `components`, `children`, `triangles` (its model's triangles), `light` | Most `triangles`, then most `components` |

Model files are read once per scene change: the editor keeps the result until an entity is spawned or
despawned, an edit is done, undone or redone, a resolved material or scene-assigned material override
changes, the selection changes (for `selection`), or the level changes.
Coalesced edits, a full undo history and pending transaction edits also invalidate the cached result.
`refresh: true` measures again anyway.

## `editor.scene_stats`

Read only. Params:

| Param | Kind | Meaning |
|---|---|---|
| `scope` | string, optional | `selection`, `level` or `all` (default). |
| `table` | string, optional | Answer only this table: `textures`, `meshes`, `lights` or `entities`. Without it, all four. |
| `limit` | integer, optional | Rows per table (default 100). The totals always cover every row. |
| `refresh` | boolean, optional | Measure again even when the scene did not change. |
| `open` | boolean, optional | `true` opens the window on this scope and table, `false` closes it. |

```json
{ "method": "editor.scene_stats", "params": { "scope": "level", "table": "meshes", "limit": 10 } }
```

Returns `{ scope, open, totals, textures?, meshes?, lights?, entities? }`:

- `totals`: `textures`, `texture_bytes`, `meshes`, `instances`, `triangles`, `lights`, `shadowed_lights`,
  `shadow_views`, `entities`, `components`.
- `textures[]`: `{ model, image, slots, width, height, format, mips, bytes, instances, entities }`.
- `meshes[]`: `{ mesh, instances, triangles, vertices, materials, triangles_total, error, entities }`.
- `lights[]`: `{ entity, name, kind, shadows, shadow_views, intensity, reach }`.
- `entities[]`: `{ entity, name, components, children, triangles, light }`.

`entities` lists in texture and mesh rows hold at most 64 entity ids; `instances` counts them all. Entity
ids are the numbers the other editor methods take.

## `editor.scene_stats_select`

Selects a row's entities, as clicking the row does. A light or entity row selects that entity; a mesh or
texture row selects every entity drawing the model. Selection is view state: no undo entry. Params:

| Param | Kind | Meaning |
|---|---|---|
| `scope` | string, optional | As above (default `all`). |
| `table` | string, required | `textures`, `meshes`, `lights` or `entities`. |
| `row` | integer, required | Row index in `editor.scene_stats` order (0 is the heaviest). |

```json
{ "method": "editor.scene_stats_select", "params": { "table": "lights", "row": 0 } }
```

Returns `{ selected, entities }`: the number of entities selected and their ids (at most 64 ids).

## Errors

Codes are in `error.data.code`.

| Code | Meaning |
|---|---|
| `scene_stats_unknown_name` | `scope` or `table` is not one of the names above. |
| `scene_stats_row_out_of_range` | `row` is past the end of the table. |

## How to check a result

- The heaviest mesh is `meshes[0]`; its `triangles_total` divided by `instances` is the triangles of one copy.
- A light that costs shadow renders shows `shadows: true` and a non-zero `shadow_views`; `totals.shadow_views`
  is what all lights in the scope add per frame.
- After `editor.scene_stats_select`, `editor.get_selection` (or the Outliner) shows the same `entities`.

## Not built

- Sorting by another column, and a scope of one sub-level at a time.
- Counted `AssetImage` handles (`MaterialImage::Asset`) that carry no CPU fallback dimensions live on
  `AssetTextureUploads` and are reported by `assets.texture_memory` rather than here.
