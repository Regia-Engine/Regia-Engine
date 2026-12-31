# Cloth tearing (agents)

Stress-guided re-meshed cloth tearing runs on top of the CPU XPBD solver (`regia_physics::cloth`,
`docs/specs/55-cloth-and-soft-body.md` § 2.5, ADR-17299). Unlike per-edge tearing—which deactivates
over-strained distance links and hides adjacent triangles—re-meshed tearing evaluates the 2D
deformation gradient and maximum principal tensile stress per triangle, assembles the separation
tensor at each free vertex (O'Brien & Hodgins 1999; Pfaff et al. 2014), duplicates the fracture
vertex, splits triangles straddling the orthogonal fracture plane along with their opposite
neighbors (zero T-junctions), interpolates UVs and pose maps, conserves mass across the split
neighborhood, and rebuilds local distance, membrane and dihedral bending constraints.

Per-step remeshing is bounded by `max_splits_per_step` and `max_added_particles`. When a step
spends its remesh budget and `fallback_per_edge` is true, remaining over-strained links fall back
to per-edge cuts (capped by `max_fallback_per_step`).

`regia_agent::cloth::install_cloth_methods` registers `cloth.tear_get` and `cloth.tear_set` on the
world's `AgentExtension` alongside the `physics.cloth_*` methods (see [Cloth and ropes](cloth.md)
and [Garments](garments.md)).

## Methods

| Method | Class | Params | Result |
|---|---|---|---|
| `cloth.tear_get` | read | `target` | `{ target, per_edge, remesh, stats }` |
| `cloth.tear_set` | play | `target`, `remesh?`, `per_edge?` | `{ target, per_edge, remesh, stats }` |

`target` is `{ name }` of a `ClothSet` solver or `garment:<entity id>`, or `{ entity }` of a
`ClothSim` or `GarmentSim` entity. Soft bodies are refused with `F0002` (`cloth_bad_param`).

Turn re-meshed tearing on for a solver, then read the settings back:

```json
cloth.tear_set {"target": {"name": "banner"}, "remesh": {"enabled": true, "toughness": 1.35, "max_splits_per_step": 4}}
```

```json
cloth.tear_get {"target": {"name": "banner"}}
```

### `remesh` object

| Field | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | Turns stress-guided re-meshed tearing on or off without dropping the rest of the settings. |
| `toughness` | number (`> 1.0`) | `1.5` | Critical principal stretch ratio above which fracture initiates or propagates. |
| `max_splits_per_step` | integer (`u32`) | `4` | Maximum vertex/triangle remesh splits executed per fixed step. |
| `max_added_particles` | integer (`u32`) | `4096` | Hard cap on total particles added by remeshing on one solver. |
| `min_edge_length` | number (`>= 0.0`) | `0.005` | Minimum length in meters of either segment in the rest pattern. On spring cloth, each child triangle on either side must also meet this minimum altitude. Smaller cuts snap to a corner. |
| `snap_fraction` | number (`[0.0, 0.5)`) | `0.15` | Minimum fraction of the original edge on either side of a cut. On spring cloth each child's shortest altitude must also reach this fraction of its longest side. |
| `fallback_per_edge` | boolean | `true` | Fall back to per-edge cuts in the same step once the remesh budget is spent. |
| `max_fallback_per_step` | integer (`u32`, `>= 1` when fallback is on) | `4` | Maximum per-edge fallback cuts per step when the remesh budget is spent. |

Pass `"remesh": null` to clear re-meshed tearing entirely. When updating an existing configuration
with an object, omitted fields keep their current values (or defaults when enabling from `null`).

### `per_edge` object

| Field | Type | Default | Meaning |
|---|---|---|---|
| `strain` | number (`> 1.0`) | `2.0` | Stretch ratio (`length / rest_length`) above which a distance link cuts. |
| `max_per_step` | integer (`u32`, `>= 1`) | `4` | Maximum distance links cut per fixed step. |

Pass `"per_edge": null` to disable per-edge tearing. Both `remesh` and `per_edge` are validated
together before either is written; any error leaves the solver unchanged.

### `stats` object

- `particles`: current live particle count (base particles plus particles added by remeshing).
- `base_particles`: particle count prior to the first remesh split.
- `added_particles`: cumulative particles created by vertex duplication and edge bisection.
- `topology_version`: monotonically increasing revision (0 until the first remesh split).
- `remesh_splits`: cumulative stress-guided vertex/triangle fracture splits executed.
- `triangles_split`: cumulative triangles bisected across their interior.
- `fallback_cuts`: cumulative per-edge fallback cuts after the remesh budget was spent.
- `torn_links`: total distance links deactivated by per-edge tearing or fallback cuts.

## Event stream (`cloth.tear`)

`events.list` includes `cloth.tear`, and `events.read` streams every tear emitted by `ClothSim` and
`GarmentSim` instances:

- **Re-meshed tear (`mode: "remesh"`):**
  `{ "mode": "remesh", "entity": u64, "step": u64, "vertex": usize, "duplicate_vertex": usize, "position": [x, y, z], "direction": [x, y, z], "stress_normal": [x, y, z], "principal_stretch": f32, "triangles_split": u32, "added_particles": u32, "topology_version": u64 }`
- **Per-edge tear or fallback cut (`mode: "per_edge"`):**
  `{ "mode": "per_edge", "entity": u64, "step": u64, "constraint": usize }`

## Offline bake and preview (`physics.cloth_preview`)

`physics.cloth_preview` accepts an optional `remesh_tear` object (same fields as `cloth.tear_set`'s
`remesh`) and returns the final torn topology and attributes for bake readback:

- `particles`: final particle count (including split-added particles).
- `triangles`: visible and retired triangle table (`visible_triangles` lists active triangles).
- `uvs`: interpolated `[u, v]` per particle (length equals `particles`).
- `remesh_splits`, `fallback_cuts`, `topology_version`: cumulative tearing counters.
- `frames`: per-sampled-step `{ step, positions }` where each frame's `positions` matches that
  step's live particle count.

Because `ClothPreview` and the in-world `ClothPlugin` / `GarmentSim` path run the exact same
deterministic CPU XPBD solver, identical inputs produce bit-identical positions, UVs, topology,
events, and `digest`.

## Errors

| Code | Reason | When |
|---|---|---|
| `F0003` | `cloth_plugin_missing` | `cloth.tear_get` or `cloth.tear_set` called without `ClothPlugin` / `ClothSet` (for non-garment targets). |
| `F0003` | `cloth_not_found` | Unknown solver name, unknown entity, or entity without a `ClothSim` or `GarmentSim`. |
| `F0002` | `cloth_bad_param` | Missing/malformed fields, unknown key, `toughness <= 1.0`, `snap_fraction` outside `[0.0, 0.5)`, `max_fallback_per_step == 0` with fallback on, or targeting a soft body. |
| `F0002` | `cloth_non_finite` | NaN or infinite numeric parameter. |
| `F0002` | `cloth_negative` | Negative `min_edge_length`. |

## Checks agents run

- **Configure and verify:** call `cloth.tear_set` with `{ target, remesh: { enabled: true, toughness: 1.35, max_splits_per_step: 4 } }`, then confirm `cloth.tear_get` echoes the exact parameters.
- **Observe fracture events:** run fixed steps while loading the cloth, then call `events.read` and verify `kind == "cloth.tear"` records arrive with unit orthogonal `direction` and `stress_normal` and increasing `topology_version`.
- **Verify determinism:** run `physics.cloth_preview` twice with identical `remesh_tear` parameters and confirm `digest`, `particles`, `uvs`, and `frames` match bit-for-bit.
