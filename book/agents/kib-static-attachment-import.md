# Static mesh attachment points (agents)

Static meshes (`.gltf`, `.glb`, `.obj`, `.fbx`, `.ply`, `.stl`, `.usd`, `.usda`, `.usdc`, `.usdz`)
can store named mesh-space attachment points in their `.meta` v5 sidecar under `attach_points`
(AST-20, KIF-1994, ADR-13598, ADR-16599).

## Format and migration

Each entry in `attach_points` has a unique non-empty `name` (up to 256 bytes, trimmed, no control
characters), a finite mesh-space `position: (x, y, z)` in meters, and a unit finite quaternion
`rotation: (x, y, z, w)` (default identity `(0.0, 0.0, 0.0, 1.0)`), capped at 1,024 entries per mesh:

```ron
(
    format_version: 5,
    id: "67e55044-10b1-426f-9247-bb680e5fe0c8",
    importer: "gltf",
    settings: "(forward: Convert, attach_points: [(name: \"muzzle\", position: (0.0, 0.25, -1.2), rotation: (0.0, 0.0, 0.0, 1.0))])",
)
```

- Removing the last attachment point omits the `attach_points` key while keeping every unrelated
  importer setting intact.
- Old `.meta` v1–v4 files migrate to v5 on load and in `regia upgrade-project --write`: ignored
  `attach_points` entries in pre-v5 sidecars are dropped while unrelated settings stay untouched.
  Files that never named a dropped key rewrite only `format_version`.
- During cooking, validated `attach_points` merge into the cooked `prefab/sockets`
  (`regia_asset::PrefabSocketSet`) sub-asset. Invalid or duplicate entries fail validation and cook.
- Import presets (`config/import_presets.ron`), **Apply to all**, and re-imports preserve per-mesh
  `attach_points` and never copy them into shared presets.

## Mesh Asset Viewer and Inspector

- **Mesh Asset Viewer**: open a static mesh and expand **Attachment points** to add, rename, move
  (position in meters, rotation in Euler degrees), or remove attachment points. Every add, move,
  rename, or remove pushes one undo step on the editor's undo stack and writes `.meta` atomically
  without dirtying the open level.
- **Inspector**:
  - An entity with `MeshSource` lists the mesh's saved attach targets under `MeshSource`.
  - A child entity whose parent has a static `MeshSource` with saved attachment points shows an
    **Attach target** selector under `Transform`; picking a target snaps the child's local
    `Transform` to that point in one undo step.
  - Any reflected component carrying a `String` field named `attach_point`, `attach_target`, or
    `socket` on a mesh entity or its child offers the mesh's saved attachment points under
    **Mesh attach target**.

## Agent method: `editor.mesh_attach_points`

| Action | Required params | Optional params | Result |
|---|---|---|---|
| `list` (default) | `path` | — | `{ path, attach_points: [{ name, position, rotation }], settings }` |
| `add` | `path`, `name` | `position` (`[0,0,0]`), `rotation` (`[0,0,0,1]`) | `{ path, attach_points, settings, undo_depth }` |
| `move` | `path`, `name` | `position`, `rotation` (at least one) | `{ path, attach_points, settings, undo_depth }` |
| `rename` | `path`, `name`, `new_name` | — | `{ path, attach_points, settings, undo_depth }` |
| `remove` | `path`, `name` | — | `{ path, attach_points, settings, undo_depth }` |
| `targets` | `entity` | — | `{ entity, mesh_path, source, targets }` (`source`: `parent`, `self`, or `none`) |
| `attach` | `entity`, `name` | `path` (override mesh path) | `{ entity, name, position, rotation, undo_depth }` |

## Errors (`data.reason`)

| Code | When |
|---|---|
| `path_outside_project` | `path` escapes the project `assets/` tree. |
| `asset_not_imported` | The mesh source has no `.meta` sidecar yet. |
| `attach_point_not_mesh` | `path` is not a static-mesh source format (or is a `builtin:` primitive). |
| `attach_point_action_unknown` | `action` is not one of `list`, `add`, `move`, `rename`, `remove`, `targets`, `attach`. |
| `attach_point_name_invalid` | Name is empty, padded with whitespace, contains control characters, or exceeds 256 bytes. |
| `attach_point_duplicate` | An attachment point with that name already exists on the mesh. |
| `attach_point_not_found` | No attachment point with that name exists on the mesh. |
| `attach_point_transform_invalid` | Non-finite position/rotation, wrong array length, or non-unit/zero quaternion. |
| `attach_point_limit` | Adding would exceed the 1,024-entry cap per mesh. |
| `attach_point_meta_invalid` | Existing `.meta` or its `settings` RON cannot be parsed (refused without overwriting). |
| `attach_point_no_project` | No editor project is open. |
| `attach_point_io` | Serializing or atomically writing `.meta` failed, or it changed on disk during the edit. Nothing was written and no undo step was added. |

Undo and redo change only the attachment points of a `.meta` that was rewritten since the edit, and are refused
when its attachment points were changed by someone else.

<!-- example-calls -->
## Example calls

```json
editor.mesh_attach_points {"action": "list", "path": "assets/props/turret.glb"}
editor.mesh_attach_points {"action": "add", "path": "assets/props/turret.glb", "name": "muzzle", "position": [0.0, 0.25, -1.2], "rotation": [0.0, 0.0, 0.0, 1.0]}
editor.mesh_attach_points {"action": "targets", "entity": 4294967296}
editor.mesh_attach_points {"action": "attach", "entity": 4294967296, "name": "muzzle"}
```
