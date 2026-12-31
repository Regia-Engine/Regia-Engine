# Foliage auto-rig and adopt (agents)

Any static plant mesh can get a skeleton without leaving the engine (spec 141 § 9.1-9.2, § 11.2, ADR-10995). The
auto-rig finds the branches in the geometry, the preset table sets the material constants, and the adopt migrator
turns a plant that sways through a `FoliageSway` material into a dynamics plant (`.plantdyn.ron` source and
`.plantdyn.bin` cooked model, see [Foliage dynamics (agents)](foliage-dynamics.md)).

## The auto-rig

`regia_asset_pipeline::plant_dynamics::auto_rig_mesh` (and `foliage.auto_rig`, `regia foliage auto-rig`) reads the
mesh's positions and triangles. Every step is deterministic: the same mesh and options give the same skeleton, the
same `.plantdyn.ron` text and the same `.plantdyn.bin` bytes.

1. **Weld and split.** Vertices at the same position (to 10 µm) are one point, so UV seams do not cut the mesh;
   triangles connect the points into parts.
2. **Leaves or wood.** A part is a **leaf cluster** when it is flat (a card or a flat leaf) or open (more than half
   of its edges are boundary edges: crossed cards). Everything else is woody: a tube's surface turns around its axis
   and only its end rings are open. A plant export's `_WIND.w` leaf weight overrides the guess.
3. **The woody body.** The part at the root (the `root` point's nearest vertex, else the lowest one) is the woody
   body. Other woody parts standing on the ground near it are more stems. A woody part with a vertex inside an
   existing branch (its section radius × 1.25 + 2 mm) is a branch of that branch: hand-built plants and plant exports
   start a side branch as a separate tube inside its parent. This repeats until nothing more joins. A woody part that
   still touches nothing is a branch whose parent the mesh left out (an export stops a tube where it gets too thin,
   and a side branch further along then floats): the nearest one within a quarter of the plant's height joins the
   nearest branch. What stays apart is counted in `floating_components` (`floating_points` says where) and binds
   like a leaf cluster.
4. **Rings.** In each woody part, the distance along the surface from its base is cut into slices of a fixed step
   (the plant's height / 96, 2 mm to 25 cm). Each connected ring of a slice is a joint at its center; its radius is
   the vertices' mean distance from the local axis.
5. **Branches.** From the root the branch follows the ring with the longest subtree; every other ring above a fork
   starts a side branch. A separate branch tube's joint is the center of its open base ring (the ring inside the
   parent); a side branch inside one welded part takes the point of the parent's axis nearest its own axis. A side
   branch shorter than two section radii is a bump and stays part of its parent.
6. **Budget.** Joints are removed until the rig fits `bone_budget`: nearly straight joints first (under 20°), then
   any, never leaving a bone longer than a quarter of a branch longer than 1 m (four segments per long branch); then
   short branches go down to one bone; then the smallest terminal branches are pruned (their vertices go to the
   parent branch). Budgets 1–3 on a plant whose root branch is longer than 1 m are refused with `plantdyn_cook_input`
   rather than dropping below four segments (spec 141 § 9.1, ADR-11749).
7. **Binding.** Every vertex is bound to one bone and a weight to its parent; a leaf cluster moves rigidly with the
   bone nearest it.
8. **Hints.** When the mesh is a plant export with `_WIND` / `_WIND_PIVOT` (layout 1, `regia_wind_layout: 1` in the
   mesh extras), the leaves come from `_WIND.w`, a side branch's base snaps to its `_WIND_PIVOT`, and at a fork the
   ring with the lower `_WIND.x` branch level continues the branch.

The report: `bone_count`, `branches`, `long_branches` (longer than 1 m), `segments_before_budget`,
`pruned_branches`, `leaf_clusters`, `leaf_vertices`, `woody_components`, `floating_components`, `unbound_vertices`
(vertices no triangle uses; they bind to the nearest bone), `root`, `level_step_m`, `height_m`, `base_radius_m` and
`hints`.

A mesh with no triangles answers `foliage_no_rig`; a mesh with only flat or open parts (leaf cards, no stem) answers
`foliage_not_a_plant`.

## Presets

| Preset | `E` (GPa) | `ρ` (kg/m³) | `ζ` | Resistance | Rustle | Trample | Heights (m) |
|---|---|---|---|---|---|---|---|
| `grass_clump` | 1.5 | 400 | 0.12 | `tall_grass` | `grass` | `meadow` | 0.05-1.5 |
| `reed` | 5 | 500 | 0.08 | `tall_grass` | `reed` | `tall_grass` | 0.5-5 |
| `fern` | 1 | 300 | 0.10 | `tall_grass` | `leaves` | `tall_grass` | 0.15-2 |
| `shrub` | 4 | 900 | 0.10 | `shrub` | `leaves` | `none` | 0.3-4 |
| `dense_shrub` | 5 | 950 | 0.12 | `dense_shrub` | `dry` | `none` | 0.3-4 |
| `broadleaf_sapling` | 6 | 850 | 0.08 | `shrub` | `leaves` | `none` | 1-6 |
| `broadleaf_tree` | 8 | 900 | 0.06 | `none` | `leaves` | `none` | 3-45 |
| `conifer` | 9 | 800 | 0.05 | `none` | `needles` | `none` | 2-70 |
| `palm` | 7 | 700 | 0.05 | `none` | `fronds` | `none` | 2-30 |
| `bamboo` | 15 | 700 | 0.05 | `dense_shrub` | `leaves` | `none` | 1.5-25 |
| `dead_tree` | 9 | 600 | 0.03 | `none` | `dry` | `none` | 1.5-40 |
| `crop` | 2 | 350 | 0.10 | `tall_grass` | `grass` | `tall_grass` | 0.3-3.5 |

Each preset also sets the leaf areal density, the drag coefficient, the reconfiguration exponent, the leaf width for
flutter, the joint clamp `α_max`, breakability and the modulus of rupture (`FOLIAGE_PRESETS`).

**Frequency band.** Field measurements put a tree's first sway frequency roughly proportional to its trunk diameter
over its height squared. A preset's band is centered on the uniform cantilever of the preset's wood
(`f = 0.1399 √(E/ρ) d / h²`, `d` the main stem's diameter a quarter of the way up it) and spans 0.25 to 3 times it (a tapered stem is stiffer than a cylinder of its base
diameter, a heavy crown is slower). Every cook reports `band` (`low_hz`, `cantilever_hz`, `high_hz`, `inside`) and
`band_warning` when the cooked or tuned plant's first mode leaves it. Nothing is refused: a warning says to check the
preset or the overrides.

## Methods

### `foliage.auto_rig { mesh, root?, bone_budget? }`

Heavy and read-only: the skeleton the auto-rig finds in a project-relative `.glb` or `.gltf` (which must resolve
inside the project; symlinks leading outside are refused). Defaults: `root` the lowest vertex cluster (`root`
coordinates must fit finite `f32` values), `bone_budget` 64 (1..=256; branches longer than 1 m require at least 4).
Answers `{ mesh, vertices, bone_budget, bones: [{ parent, branch, pivot, tip, radius_m }], report }` with the report
above. Nothing is written.

```json
foliage.auto_rig { "mesh": "plants/oak.glb", "bone_budget": 48 }
```

### `foliage.adopt { mesh, entity?, preset?, sway?, root?, bone_budget?, out_dir? }`

The migrator. It rigs the mesh, picks a preset, writes `<stem>.plantdyn.ron` and `<stem>.plantdyn.bin` beside the
mesh (or in `out_dir`, which and whose derived output paths must stay inside the project) through exclusive unique
temporary files, and only then drops the sway stage of `entity`'s material. Passing `entity` also requires the
`edit_scene` permission in addition to `assets` (`F0012` without it, before writing files or modifying the material);
without `entity`, `assets` alone suffices. The material itself stays (its surface is unchanged), and a failed publish
restores any previously written `.plantdyn.bin`, so a failed adopt changes nothing.

- **The sway** it matches is the entity material's `FoliageSway` (`sway.from` `entity`), else `sway: { stiffness,
  height_m }` (`param`), else the default 0.03 m per m/s over 2 m (`default`).
- **The match**: the sway bends the plant's top by `min(stiffness × 10, height_m / 2) × min(H / height_m, 1)²` at
  10 m/s; each preset's cooked plant bends by its static response to a 10 m/s wind on the same rig. The preset with
  the closest top deflection wins (`candidates` lists them best first with `tip_deflection_m`, `sway_offset_m` and
  `score`), among the presets whose height range holds the mesh. `preset` skips the match.
- **The document** names the mesh, `binding: AutoRig(root)`, the preset, the bone budget and the auto-rig's skeleton
  (so the editor can show and edit it). Re-cooking it gives the written `.plantdyn.bin` byte for byte.
- **The answer**: `{ mesh, source, cooked, preset, sway, candidates, bone_count, first_mode_hz, modes: [{ hz, zeta
  }], band, band_warning, entity, sway_dropped, report }`.

```json
foliage.adopt { "mesh": "plants/oak.glb", "entity": 4294967297 }
foliage.adopt { "mesh": "plants/fern.glb", "preset": "fern", "out_dir": "plants/cooked" }
```

## The impostor of an exported plant

The rig moves the mesh levels only. A plant exported with a billboard also carries a capture atlas, and the scatter
layer draws it past the switch distance with the scatter wind sway, without bones. How to use it:
[procgen](procgen.md), from export to scene. The two crossed quads in the same file are for other programs.

## Errors

| Code | When |
|---|---|
| `F0002` | `data.reason` `missing_param` (no `mesh`), `bad_path` (`..`, absolute path, or symlink/derived output leading outside the project), `out_of_range` (`bone_budget` outside 1..=256, `root` outside finite `f32` range, or a `sway` value out of range), `wrong_type` |
| `F0003` | `not_found`: no such mesh file, or `entity` has no `MeshRenderer`; `no_pipeline`: a runtime build without the asset pipeline (the methods run in the editor, which installs `regia_agent::FoliageRigHook`) |
| `F0012` | `foliage.adopt` was called with `entity` without the `edit_scene` permission (no files are written and the material stays unchanged) |
| `foliage_not_a_plant` | Not a `.glb` / `.gltf`, not a glTF, no triangle primitive, or no woody body (only leaf cards) |
| `foliage_no_rig` | The mesh has no triangles to rig |
| `foliage_unknown_preset` | `preset` is not a row of the table |
| `plantdyn_cook_write` | A file could not be written (the output folder is a file or not writable, or a destination is a directory); any previous cooked binary is restored and nothing was changed |
| `plantdyn_cook_input`, `plantdyn_cook_eigen`, `plantdyn_cook_meshlets` | The cook refused the input (including budgets 1–3 on a root branch longer than 1 m or a non-finite `root`) |

## The command line

`regia foliage adopt <mesh> [--preset P] [--stiffness S] [--height H] [--root X,Y,Z] [--bone-budget N] [--out-dir
DIR] [--mesh-name NAME] [--json]` writes the two files (it has no material to change; drop the sway stage in the
project when the files are in). `regia foliage auto-rig <mesh> [--root X,Y,Z] [--bone-budget N] [--json]` prints the
report.

## Checks

- `cargo test -p regia_asset_pipeline --test plant_auto_rig`: the auto-rig against every starter plant export (each
  export branch pivot within 5 cm of a bone joint, bone count within ±10 % of the export's segments, with and without
  the wind hints), the corpus static shrub (one connected skeleton, every vertex bound, 69 leaf clusters attached),
  determinism, the budgets 16, 64 and 256, the band warning, and the adopt write order.
- `cargo test -p regia_agent --lib foliage_auto_rig`: the methods' defaults and codes, and the sway kept until the
  files are written.
