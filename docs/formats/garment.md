# Garment source format (`.garment.ron`)

A character garment made of several cloth layers: sim and render meshes, sewing-pattern rest shapes, vertex maps,
stitches, an optional volumetric trim, body colliders, solver parameters and a LOD chain. ADR-16642, ADR-16745.

| | |
|---|---|
| Suffix | `.garment.ron` |
| Registry name (`cargo xtask check-formats`) | `garment` |
| Version | 1 |
| Types | `regia_physics::cloth::garment` (`GarmentSource`), pure Rust with no GPU dependency |
| `regia upgrade-project` | Recognizes the file, leaves a version 1 file unchanged and refuses a newer one |
| Fuzz target | `garment-ron` |
| Corpus | `garment/v1.garment.ron` |

**What runs today.** The engine cooks a garment with its LOD chain, binds it to a skeleton and simulates it with the
XPBD solver on the CPU or the learned solver on the graphics device ([Cooking and preview](#cooking-and-preview)).
`GarmentSim` in `regia_framework::cloth::garment` puts it on a character. The learned solver needs the file `model`
names and has no contact stage yet: `collision`, `layer_gap`, `query_radius`, `gamma`, the contact values and the
`friction` map have no effect on it.

`.cloth.ron` ([cloth-ron.md](cloth-ron.md)) stays the format of a single cloth and is unchanged.

## Reading and writing

- `GarmentSource::from_ron_str` reads `format_version` before the rest, so a newer file always answers
  `garment_unsupported_version`, even when it has fields this build does not know. It then parses the file and
  checks every rule on this page that does not need the referenced meshes.
- Unknown fields are refused at every depth. That includes the parts that share a type with `.cloth.ron`
  (`sim_mesh`, `render_mesh`, `maps`, `xpbd_fallback`, `xpbd_overrides`), although `.cloth.ron` itself ignores them.
- No number may be NaN or infinite, and a number too large for `f32` is refused.
- `GarmentSource::to_ron_string` checks the garment first, so a file it writes always loads. It writes the fields in
  the order of this page and the maps in name order. Reading that text and writing it again gives the same bytes.

```ron
(
  format_version: 1,
  name: "crew_flight_jacket",
  skeleton: Some("crew_rig.glb"),
  solver: Auto,
  model: Some((
    path: "models/regia_cloth_v1.clothnet.bin",
    blake3: "0000000000000000000000000000000000000000000000000000000000000000",
  )),
  layers: [
    (
      name: "tunic",
      layer_index: 0,
      sim_mesh: (source: "crew_tunic_sim.glb", node: "Tunic_Sim"),
      render_mesh: Some((source: "crew_tunic.glb", node: "Tunic_Render", section: 0)),
      layer_gap: 0.004,
      pattern_rest: UvPattern(uv_set: 0, meters_per_uv: 1.0),
      rest_dihedrals: FromRestMesh,
      maps: {
        "tri_ke": Sparse(default: 10.0, entries: []),
        "tri_ka": Sparse(default: 20.0, entries: []),
        "edge_ke": Sparse(default: 0.001, entries: [(42, 0.005)]),
        "density": Sparse(default: 0.2, entries: []),
        "friction": Sparse(default: 0.6, entries: []),
        "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]),
        "attach": Sparse(default: 0.0, entries: [(2, 0.5), (3, 0.5)]),
      },
      attach_slack: 0.005,
      attach_damping: 0.02,
      joint_pins: [
        (vertex: 0, joint: "clavicle_l"),
        (vertex: 1, joint: "clavicle_r"),
      ],
    ),
    (
      name: "jacket",
      layer_index: 1,
      sim_mesh: (source: "crew_jacket_sim.glb", node: "Jacket_Sim"),
      render_mesh: Some((source: "crew_jacket.glb", node: "Jacket_Render", section: 0)),
      layer_gap: 0.005,
      pattern_rest: UvPattern(uv_set: 0, meters_per_uv: 1.0),
      rest_dihedrals: Authored(default_rad: 0.0, overrides: [
        (edge: (18, 19), angle_rad: 0.65),
      ]),
      maps: {
        "tri_ke": Sparse(default: 18.0, entries: []),
        "tri_ka": Sparse(default: 35.0, entries: []),
        "edge_ke": Sparse(default: 0.004, entries: []),
        "density": Sparse(default: 0.35, entries: []),
        "friction": Sparse(default: 0.6, entries: []),
        "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]),
        "attach": Sparse(default: 0.0, entries: []),
      },
    ),
  ],
  stitches: [
    (a_layer: 0, a_vertex: 14, b_layer: 1, b_vertex: 28, rest_length: 0.004, stiffness: 1000.0, weld: false),
  ],
  tets: None,
  collision: (
    proxies: ["pelvis_cap", "spine_cap", "upper_arm_l_cap", "upper_arm_r_cap"],
    stand_ins: [
      (joint: "spine_02", shape: Capsule(half_height: 0.14, radius: 0.13, axis: Y), offset: (0.0, 0.0, 0.0), friction: 0.5),
    ],
    body_mesh: Some((
      mesh: (source: "crew_body_col.glb", node: "Body_Col"),
      contact_radius: 0.002,
      friction: 0.5,
    )),
  ),
  learned_params: (
    dt: 0.0033333334,
    substeps: 5,
    iterations: 10,
    min_iterations: 5,
    dat: true,
    query_radius: 0.02,
    gamma: 0.85,
    contact_radius: 0.002,
    contact_stiffness: 1000.0,
    friction_eps: 0.01,
    attach_stiffness: 500.0,
    stitch_stiffness: 1000.0,
    damping: 0.1,
    gravity_scale: 1.0,
    wind_scale: 1.0,
    inertia_scale: 1.0,
    teleport_distance: 2.0,
    learned_max_distance: 15.0,
    max_substeps_per_frame: 10,
  ),
  xpbd_fallback: (
    substeps: 4,
    iterations: 1,
    damping: 0.2,
    stretch_compliance: 1.0,
    shear_compliance: 1.0,
    bend_compliance: 1.0,
    collision_thickness: 0.008,
    self_collision: Spheres(radius: 0.004),
  ),
  lods: [
    (
      distance_m: 15.0,
      preferred_solver: Xpbd,
      layers: [
        (name: "tunic", sim_mesh: (source: "crew_tunic_lod1.glb", node: "Tunic_LOD1"), render_mesh: None),
        (name: "jacket", sim_mesh: (source: "crew_jacket_lod1.glb", node: "Jacket_LOD1"), render_mesh: None),
      ],
      xpbd_overrides: (substeps: Some(4), iterations: Some(1)),
      learned_overrides: (),
    ),
    (
      distance_m: 35.0,
      preferred_solver: Skinned,
      layers: [],
      xpbd_overrides: (),
      learned_overrides: (),
    ),
  ],
)
```

## Top-level fields

| Field | Type | Default | Rule |
|---|---|---|---|
| `format_version` | `u32` | required | `1`. |
| `name` | `String` | required | Not empty, at most 128 UTF-8 bytes. |
| `skeleton` | `Option<String>` | `None` | glTF file of the skeleton, relative to this file. `None` uses the skeleton of the entity that wears the garment when it has one, and otherwise the entity's transform. See [Skeleton](#skeleton). |
| `solver` | `Auto`, `LearnedGpu`, `Xpbd`, `Skinned` | `Auto` | `Auto` asks for the learned GPU solver where the device can run it and XPBD elsewhere; `Skinned` asks for no simulation. |
| `model` | `Option<(path, blake3)>` | `None` | Trained model file and its BLAKE3 hash as 64 lowercase hexadecimal digits. Required when `solver` or a LOD's `preferred_solver` is `Auto` or `LearnedGpu`. |
| `layers` | list | required | 1 to 16 layers, see [Layers](#layers). |
| `stitches` | list | `[]` | At most 65,535, see [Stitches](#stitches). |
| `tets` | `Option<..>` | `None` | See [Volumetric trim](#volumetric-trim). |
| `collision` | struct | empty | See [Collision](#collision). |
| `learned_params` | struct | defaults | See [Learned solver parameters](#learned-solver-parameters). |
| `xpbd_fallback` | `ClothParams` | defaults | Parameters of the XPBD solver: the fields and ranges of `params` in [cloth-ron.md](cloth-ron.md), with other compliances. See [XPBD parameters](#xpbd-parameters). |
| `lods` | list | `[]` | At most 4, see [LOD chain](#lod-chain). |

## Layers

| Field | Type | Default | Rule |
|---|---|---|---|
| `name` | `String` | required | Not empty, at most 64 UTF-8 bytes, unique in the garment. |
| `layer_index` | `u8` | required | Order from the body outward; higher is farther out. |
| `sim_mesh` | `(source, node)` | required | glTF file, relative to this file, and node. Neither may be empty. |
| `render_mesh` | `Option<(source, node, section)>` | `None` | glTF node and primitive index; `None` draws the sim mesh. |
| `layer_gap` | `f32` | `0.004` | Extra separation to the other layers in meters, `>= 0`. |
| `pattern_rest` | enum | required | `UvPattern(uv_set, meters_per_uv)`: the flat sewing pattern in UV set `0` or `1`, `meters_per_uv > 0`. `RestMesh3d`: the 3D rest triangles. |
| `rest_dihedrals` | enum | required | `Flat`, `FromRestMesh`, or `Authored(default_rad, overrides: [(edge: (a, b), angle_rad)])`. Angles are in radians in `(-pi, pi]`. An edge joins two different vertices and is listed once, in either order. |
| `maps` | map | `{}` | Vertex maps by name, below. |
| `attach_slack` | `f32` | `0.0` | Distance in meters a vertex may be from its target before the attachment pulls, `>= 0`. |
| `attach_damping` | `f32` | `0.0` | Damping of the attachment in **seconds**, `>= 0`: the force per unit of relative velocity divided by the stiffness. |
| `joint_pins` | list of `(vertex, joint)` | `[]` | Vertices pinned to one joint, each listed once. |

A map is `Dense([..])`, one value per sim vertex, or `Sparse(default, entries: [(vertex, value)])`. A map name, and a
vertex in a sparse map, is listed once. Other names are refused.

| Map name | Default | Range | Meaning |
|---|---|---|---|
| `tri_ke` | `10.0` | `>= 0` | Membrane stretch/shear stiffness in N/m (triangle uses mean of its 3 vertices). |
| `tri_ka` | `20.0` | `>= 0` | Membrane area bulk stiffness in N/m (`bulk = tri_ka + tri_ke`). |
| `edge_ke` | `1e-3` | `>= 0` | Hinge dihedral bending stiffness in N (hinge uses mean of its 4 vertices). |
| `density` | `0.2` | `> 0` | Areal fabric mass density in `kg/m²`. |
| `friction` | `0.6` | `0..=2` | Surface Coulomb friction coefficient. |
| `pin` | `0.0` | `0.0` or `1.0` | `1.0` follows the skinned pose exactly; no other value than `0.0` and `1.0` is accepted. |
| `attach` | `0.0` | `0..=1` | Soft pose-attachment spring weight; `attach_stiffness` times this is the spring's N/m. |
| `reach` | unlimited | `>= 0` | Optional hard sphere radius (m) around skinned pose target. |
| `standoff` | unused | finite | Optional signed half-space standoff (m) along pose normal. |
| `sim_mix` | `1.0` | `0..=1` | Output blend factor between skinned pose and simulated position (`0` = skinned). |

### Attachments and pins

An attachment holds vertex `i` near its target `t_i` with the energy

```text
E = 1/2 * attach_stiffness * attach[i] * max(0, |x_i - t_i| - attach_slack)^2
```

so this spring has no force inside the slack radius and none appears suddenly at its edge. `attach_damping` adds the force
`-attach_damping * attach_stiffness * attach[i] * v_rel`, where `v_rel` is the velocity of the vertex relative to its
target: a vertex that moves with its target is not held back. The damping acts inside the slack radius too, where it
takes the vertex along with a moving target.

A vertex with `pin` `1.0` follows its skinned position exactly. When the vertex is also in `joint_pins` it follows one
joint instead: its target is `joint_world * joint_bind_inverse * rest_position`, with the rest position in the
skeleton's bind-pose model space. A vertex in `joint_pins` whose `pin` is `0.0`, or that has no `pin` map, is refused
with `garment_asset_invalid`.

## Skeleton

- With `skeleton: Some(file)` the joints named by `joint_pins` and `stand_ins` are checked when the garment is cooked.
- With `None` they are checked when the garment is bound to an entity. If that entity has no skeleton, a garment with
  `joint_pins` or `stand_ins` is refused with `garment_bind_no_skeleton`; any other garment follows the entity's
  transform.
- A joint name the skeleton does not have is `garment_asset_invalid`.

## Stitches

`(a_layer, a_vertex, b_layer, b_vertex, rest_length, stiffness, weld)` holds two vertices together.

- The layers are indices into `layers`. The two ends may not be the same vertex.
- `rest_length` is in meters, `>= 0`.
- `stiffness` is a plain number in N/m, `>= 0`; `0.0` holds nothing. Without it the stitch uses
  `learned_params.stitch_stiffness`.
- `weld: true` merges the two vertices into one. It needs `rest_length: 0.0` and both vertices in the same layer. The
  default is `false`.

## Volumetric trim

| Field | Type | Default | Rule |
|---|---|---|---|
| `source` | `(source, node)` | required | glTF node whose vertices the tetrahedra use. |
| `tets` | list of 4 indices | required | 1 to 32,768 tetrahedra, each with four different vertices. |
| `youngs_modulus` | `f32` | `100000.0` | Pascals, `> 0`. |
| `poissons_ratio` | `f32` | `0.45` | `>= 0` and `< 0.499`. |
| `density` | `f32` | required | kg/m³, `> 0`. |
| `attach_stitches` | list | `[]` | At most 65,535 stitches to the layers. |

In `attach_stitches` the `a` side is a layer vertex and the `b` side is a vertex of the trim: `b_layer` is **the number
of layers in the garment**, and `b_vertex` is an index into `source`. They are springs, never welds. Adding or removing
a layer changes the number, so a file that was not updated is refused instead of being attached to a layer.

## Collision

- `proxies`: names of body proxies on the skeleton, not empty and listed once. An empty list means every proxy under
  the same skinned root.
- `stand_ins`: colliders written here, `(joint, shape, offset, friction)`. The shape is `Sphere(radius)` or
  `Capsule(half_height, radius, axis)` with `axis` `X`, `Y` or `Z`; `radius > 0`, `half_height >= 0`. `offset` is in the
  joint's space in meters, `friction` in `0..=2`.
- `body_mesh`: `Option<(mesh, contact_radius, friction)>`, a skinned collision mesh with `contact_radius >= 0` in
  meters and `friction` in `0..=2`.

Proxies and stand-ins together are at most 64.

## Learned solver parameters

| Field | Default | Range | Meaning |
|---|---|---|---|
| `dt` | `1.0 / 300.0` | `1e-4..=1/30` | Substep size in seconds. |
| `substeps` | `5` | `1..=16` | Nominal substeps per 60 Hz frame. |
| `iterations` | `10` | `1..=30` | Default per-substep solver iterations. |
| `min_iterations` | `5` | `1..=iterations` | Floor for adaptive GPU-budget iteration shedding. |
| `dat` | `true` | `bool` | Truncate steps so that surfaces cannot pass through each other. |
| `query_radius` | `0.02` | `1e-3..=0.2` | Distance searched for contacts (m). |
| `gamma` | `0.85` | `0.1..=0.99` | Fraction of the safe distance a truncated step may use. |
| `contact_radius` | `0.002` | `1e-4..=0.05` | Half-thickness per cloth surface (m). |
| `contact_stiffness` | `1000.0` | `> 0` | Quadratic contact penalty stiffness in N/m. |
| `friction_eps` | `0.01` | `1e-5..=1.0` | Tangential velocity mollifier threshold (m/s). |
| `attach_stiffness` | `500.0` | `>= 0` | Spring stiffness in N/m that scales the `attach` map. |
| `stitch_stiffness` | `1000.0` | `>= 0` | Default stitch stiffness in N/m when a stitch omits its own. |
| `damping` | `0.1` | `0..=20` | Post-substep velocity damping (`1/s`). |
| `gravity_scale` | `1.0` | `-4..=4` | Multiplier on level gravity. |
| `wind_scale` | `1.0` | `0..=10` | Multiplier on scene and field wind. |
| `inertia_scale` | `1.0` | `0..=1` | World-space root inertia fraction. |
| `teleport_distance` | `2.0` | `> 0` | Root jump that resets the garment to its pose (m). |
| `learned_max_distance` | `15.0` | `> 0` | Distance beyond which the learned solver hands over to XPBD (m). |
| `max_substeps_per_frame` | `10` | `1..=32` | Cap on substeps executed in a single late frame. |

The XPBD solver reads two of these fields, `attach_stiffness` and `stitch_stiffness`, so that a garment holds together
the same way under either solver.

## XPBD parameters

`xpbd_fallback` has the fields and ranges of `params` in [cloth-ron.md](cloth-ron.md), but the cooker derives every
stiffness from the vertex maps, so three fields mean something else here and three are not used:

| Field | In a garment |
|---|---|
| `stretch_compliance`, `shear_compliance`, `bend_compliance` | Multipliers on the compliance that follows from the maps. Default `1.0`; `2.0` is half as stiff and `0.0` is rigid. |
| `pull_compliance` | Not used: the attachment's compliance is `1 / attach_stiffness`. |
| `density`, `friction` | Not used: the `density` map gives the mass, and the colliders give the friction. |

Every other field keeps the default it has in `.cloth.ron`.

`damping` also acts on the speed that gravity adds in a substep, so a garment at rest carries `1 - damping * h` of its
weight, where `h` is the length of a substep in seconds: with `damping: 10.0` and 16 substeps at 60 Hz that is 1 % less.
More substeps are not always more accurate. The solver computes in `f32` world coordinates, and gravity moves a vertex
by `g * h^2` in a substep: 2.7e-6 m with 32 substeps, where 10 m from the world origin two neighboring `f32` values are
already 1e-6 m apart.

## Units and importer mapping

| Value | Unit | Definition |
|---|---|---|
| `tri_ke`, `tri_ka` | N/m | Membrane energy per rest area: a triangle of rest area `A` has the energy `A * W(F)`, below. |
| `edge_ke` | N (N·m of torque per meter of hinge) | `E = 1/2 * edge_ke * L_rest * (theta - theta_rest)^2`, `L_rest` the rest length of the hinge edge and the angles in radians. |
| `attach_stiffness` | N/m | Per unit of `attach`. |
| `attach_slack` | m | |
| `attach_damping` | s | Force per relative velocity (N·s/m) divided by the spring stiffness (N/m). |
| `density` | kg/m² | |
| Stitch `stiffness`, `stitch_stiffness` | N/m | |
| `contact_stiffness` | N/m | |

With `F` the in-plane deformation gradient and `J` the ratio of deformed to rest area,

```text
W(F) = tri_ke/2 * (|F|^2 - 2) - tri_ke * (J - 1) + (tri_ka + tri_ke)/2 * (J - 1)^2
```

For small strains this is an isotropic sheet in plane stress whose shear modulus times thickness is `tri_ke` and whose
first Lamé parameter times thickness is `tri_ka`. The XPBD solver holds that small-strain sheet; under large strains
the two solvers differ.

To write a garment from other tools' numbers:

- **Fabric with a Young's modulus `E`, thickness `h` and Poisson ratio `nu`**: `tri_ke = E*h / (2*(1 + nu))` and
  `tri_ka = E*h*nu / (1 - nu^2)`. Back again, `nu = tri_ka / (tri_ka + 2*tri_ke)` and `E*h = 2*tri_ke*(1 + nu)`.
- **Fabric with a bending rigidity `D`** (N·m): each hinge has `D / w_h`, where `w_h` is the width of cloth it bends:
  the area of its two triangles over its length, which is the spacing of the rows for hinges along the rows of a
  regular mesh. The value of a vertex is **the mean of `D / w_h`** over the hinges it is one of the four vertices of.
  Do not average the widths first. How well the cloth then keeps `D` depends on the triangles. Equilateral ones bend
  alike in every direction, and a strip of them sags within 10 % of the beam formula. Square cells cut by a diagonal
  fold along the diagonals too: with `D` over the row spacing on every vertex such a strip sags about a quarter more,
  and a finer grid of the same pattern does not remove that.
- **Springs to the body with stiffness `k_i`** (N/m): `attach_stiffness = max(500, largest k_i)` and
  `attach[i] = k_i / attach_stiffness`, since `attach` may not be above 1.
- **Dampers beside those springs with coefficient `c_i`** (N·s/m): `attach_damping` is the median of
  `c_i / (attach_stiffness * attach[i])` weighted by `attach[i]`. Dividing by the mass instead gives a wrong unit.
- **Rest length of such a spring** (m): `attach_slack`. Slack is per layer, so a layer with several rest lengths needs
  one value for all of them.
- **Joint pins** are for attachments the source marks as fixed or locked, or gives an infinite stiffness. A finite
  spring stays an `attach`, however stiff it is and even without slack; the reader never turns one into the other.

A learned model is trained on a range of these values. The file format does not limit them to that range.

## Cooking and preview

`CookedGarment::cook` (`regia_physics::cloth::garment::build`) takes the parsed file and the sim mesh of every layer.
`bind` then resolves the skeleton, and `BoundGarment::build_solver` gives the `ClothSolver` that a game puts in its
`ClothSet`. `ClothPreview` (`regia_physics::cloth::preview`) steps that same solver without a `World` or a renderer,
for editors and exporters; its results are bit for bit those of the game path. The agent method `physics.cloth_preview`
runs it on a garment and meshes given in the call. As in a game, the positions blend in from the pose over the first 30
fixed steps after a start, a reset or a teleport, so read a drape after them.

`GarmentAsset::cook` (`regia_physics::cloth::garment::lod`) does the same for every LOD, the render meshes, the trim and
the body mesh; `regia_asset_pipeline::garment_cook::load_garment` opens the files a garment names and calls it.

What the XPBD path does with a garment:

- Every triangle is one membrane constraint, every hinge one dihedral constraint, and every stitch a spring that never
  tears. The angle at a hinge is measured without its sign, so an authored angle holds the fold's size but not its
  side.
- Welded vertices are one particle. If they disagree, the strongest hold counts: the largest `attach` and `pin`, the
  smallest `reach`, `standoff` and `sim_mix`.
- `layer_gap` is one distance for the whole garment, the largest of the layers, and is only used when layers have
  different `layer_index` values. Layers only push each other when `self_collision` is on.
- The `tets` trim runs beside the layers. No render mesh shows it.
- `collision.body_mesh` follows the skeleton and keeps the cloth outside.
- The solver has one friction per collider, not per vertex: a contact uses the `friction` of the proxy, stand-in or
  body mesh. The `friction` map has no effect.

## LOD chain

The top level is LOD 0; each entry of `lods` is the next one.

| Field | Type | Default | Rule |
|---|---|---|---|
| `distance_m` | `f32` | required | `> 0` and greater than the one before. |
| `preferred_solver` | as `solver` | required | Solver asked for at this LOD. |
| `layers` | list of `(name, sim_mesh, render_mesh)` | `[]` | Coarser meshes for layers of the garment, by layer name, each listed once. Must be empty for `Skinned`. |
| `xpbd_overrides` | struct | `()` | The `overrides` of a `.cloth.ron` LOD, applied to `xpbd_fallback`. |
| `learned_overrides` | struct | `()` | `dt`, `substeps`, `iterations`, `min_iterations` and `dat`, each `Some(..)` or absent, applied to `learned_params`. |

The ranges hold for the parameters after the overrides. For example, a LOD that lowers `iterations` below the garment's
`min_iterations` must lower `min_iterations` too.

## What the reader cannot check

These rules need the referenced files, so a garment that loads can still break them. `CookedGarment::cook` checks the
second to fifth, and `GarmentAsset::cook` does for every LOD; the first is for the code that opens the files
(`regia_asset_pipeline::garment_cook`):

- the files exist and stay inside the project, and the model's bytes match `blake3`;
- vertex indices in maps, hinges, stitches and tetrahedra are inside their meshes, and a dense map has one value per
  vertex;
- all layers together have at most 65,535 welded vertices;
- a mesh with `UvPattern` has that UV set, and no triangle has a pattern area below 1e-10 m²;
- the joints of `joint_pins` and `stand_ins` are in the skeleton.

A body mesh has at most 16,384 triangles, which cooking checks.

## Error codes

| Code | When |
|---|---|
| `garment_asset_invalid` | The text does not parse, has an unknown field or a repeated entry, or a value is out of range. Also a vertex in `joint_pins` that is not pinned, a joint the skeleton does not have, and a mesh that does not fit the maps. |
| `garment_unsupported_version` | The file is newer than this build reads. |
| `garment_bad_layer` | No layers or too many; an empty, too long or repeated layer name; a LOD that names an unknown or repeated layer, or a `Skinned` LOD with layers. |
| `garment_bad_stitch` | Too many stitches, a layer that does not exist, a vertex stitched to itself, a bad rest length or stiffness, or a weld that cannot be one. When cooking: a stitched vertex past its mesh, or a weld that collapses a triangle. |
| `garment_bad_pattern` | `UvPattern` with a UV set other than 0 or 1, or a scale that is not greater than 0. When cooking: a mesh without that UV set, or a triangle without area. |
| `garment_bind_no_skeleton` | The garment has `joint_pins` or `stand_ins`, names no skeleton, and is bound to an entity without one. |

## Follow-up formats of the learned solver

These two binary formats belong to the learned GPU solver (spec 55 § 11, ADR-15602, ADR-15607). `.clothnet.bin` is read
(`regia_physics::cloth::learned::weights`) and written by `regia cloth train` (`regia_asset_pipeline::cloth_train`).
`.garment.bin` is **not implemented**: garments are cooked from their source when they load. Neither has a row in
`format-hashes.ron`, and the layouts may be refined until they freeze.

| Format | Suffix | Registry name | Version | Role | `regia upgrade-project` |
|---|---|---|---|---|---|
| Cooked garment | `.garment.bin` | `cooked-garment` | 1 | Runtime garment payload (`FCKD` wrapper, `RGRM` payload) | Rebuilt from source, never migrated |
| Learned cloth model | `.clothnet.bin` | `clothnet` | 1 | Trained weights, architecture header and provenance (`RCLN`) | Listed, never rewritten |

Planned places: the `.garment.bin` loader in `regia_physics::cloth::garment`, its writer in
`regia_asset_pipeline::garment_cook` (which today loads the source files), the
training writer in `regia_asset_pipeline::cloth_train`, corpora `cooked-garment/v1.garment.bin` and
`clothnet/v1.clothnet.bin`, fuzz targets `garment-bin` and `clothnet-bin`.

### Cooked garment: `.garment.bin` (payload v1)

Wrapped in the standard cooked header (`FCKD`, `docs/specs/12-assets.md` § 4) with type path
`regia_physics::cloth::garment::GarmentAsset`. Payload is little-endian, 4-byte aligned, no compression inside the
payload (the outer `FCKD`/pak layer handles compression). Strings are `u32 byte_len` + UTF-8 + zero padding to
4-byte alignment; arrays are `u32 count` + elements.

Header prefix: magic `"RGRM"` (`[u8; 4]`), `u32 version` (`1`), `name` (string), `u8 default_solver` (`0 = Auto`,
`1 = LearnedGpu`, `2 = Xpbd`, `3 = Skinned`), `u8 has_model` (`0` or `1`), `u16 flags` (bit 0 `has_tets`, bit 1
`has_body_mesh`, bit 2 `has_xpbd_fallback`), optional `model_path` (string) + `model_blake3` (`[u8; 32]`),
`proxies` (`u32 count` + strings), `stand_ins` (`u32 count` + `{ joint: string, u8 kind (0 sphere, 1 capsule),
u8 axis, u16 pad, f32 radius, f32 half_height, f32[3] offset, f32 friction }`), optional `body_mesh`
(`u32 verts, u32 tris, f32 contact_radius, f32 friction`, `f32[3]` rest positions, `u8[4]` joints + `u8[4]` weights
per vertex, `u32[3]` triangles), `learned_params_ron` (canonical RON string), `xpbd_params_ron` (canonical RON
string), `u32 lod_count`, then per LOD (`0..lod_count`):

| Block | Layout |
|---|---|
| LOD header | `f32 distance_m, u8 preferred_solver, u8 has_xpbd_data, u16 reserved, u32 vertex_count, u32 triangle_count, u32 hinge_count, u32 edge_count, u32 stitch_count, u32 layer_count, u32 tet_count` |
| Layer table | `layer_count` × `{ name: string, u8 layer_index, u8 pad[3], f32 layer_gap, u32 vertex_offset, u32 vertex_count, u32 tri_offset, u32 tri_count }` |
| Rest positions | `vertex_count` × `f32[3]` (model space, meters) |
| Vertex masses & layers | `vertex_count` × `{ f32 mass, u8 layer_index, u8 pin, u16 pad }` |
| Vertex material maps | `vertex_count` × `{ f32 tri_ke, f32 tri_ka, f32 edge_ke, f32 density, f32 friction, f32 attach, f32 reach, f32 standoff, f32 sim_mix }` |
| Joint skin weights | `u32 count` (`0` or `vertex_count`) × `{ u8[4] joints, u8[4] weights (sum 255) }` |
| Triangles & 2D rest `D_m` | `triangle_count` × `{ u32[3] indices, f32 area, f32[4] dm_inv (dm00, dm01, dm10, dm11) }` (sorted by `(layer_index, i, j, k)`) |
| Hinges & rest dihedrals | `hinge_count` × `{ u32 v0, u32 v1, u32 v2, u32 v3, f32 rest_length, f32 rest_angle, f32 edge_ke }` (shared edge `(v2, v3)`, wings `v0, v1`, sorted by `(v2, v3)`) |
| Unique mesh edges | `edge_count` × `{ u32 a, u32 b, f32 rest_length }` (sorted by `(a, b)`, `a < b`, used for EE contact and strain guard) |
| Runtime stitches | `stitch_count` × `{ u32 a, u32 b, f32 rest_length, f32 stiffness }` (sorted by `(a, b)`) |
| Graph adjacency (CSR) | `(vertex_count + 1)` × `u32 nbr_offsets`, then `u32 nbr_len` + `u32[] nbr_indices` (sorted ascending per vertex; union of triangle edges + stitches, used by `MeanGraphBlock`) |
| 2-ring exclusion (CSR) | `(vertex_count + 1)` × `u32 ring2_offsets`, then `u32 ring2_len` + `u32[] ring2_indices` (sorted ascending per vertex; vertices within `<= 2` hops of `v` in the mesh+stitch graph) |
| Volumetric tets (optional) | `tet_count` × `{ u32[4] indices, f32 rest_volume, f32[9] dm_inv_3x3, f32 mu, f32 lambda }` |
| Render bindings | `layer_count` × `{ u32 bind_count, bind_count × (u32 sim_tri, f32 u, f32 v, f32 d, f32[2] uv), u32 render_tri_count, render_tri_count × u32[3] }` |
| Pre-cooked XPBD block | Present iff `has_xpbd_data == 1`: `u32 constraint_count` + Spec 55 § 4.3 XPBD constraint records (stretch, shear, bend) so `LearnedGpu -> XpbdLod` fallback needs zero runtime cooking |
| LOD overrides | `learned_overrides_ron` (string), `xpbd_overrides_ron` (string) |

**Loader validation:** checks magic `"RGRM"`, version (`> 1` -> `garment_unsupported_version`), every count against
remaining bytes before allocating, every vertex/triangle/layer/CSR index in range, strictly sorted CSR lists,
positive triangle areas, finite floats, no truncation and zero trailing bytes (`garment_asset_invalid`). Cooking
the same source and `AssetId` twice always produces identical bytes.

### Learned cloth model: `.clothnet.bin` (v1)

Standalone little-endian, 4-byte-aligned binary file holding one trained `LearnedOptimizer` checkpoint (Spec 55
§ 11.4). Not wrapped in `FCKD` (so the training CLI, runtime loader and content-hash verifier read the exact same
bytes on disk or inside a pak).

#### Fixed header (96 bytes)

| Offset | Size | Type | Field | Rule |
|---|---|---|---|---|
| `0` | `4` | `[u8; 4]` | `magic` | `"RCLN"` |
| `4` | `4` | `u32` | `format_version` | `1` (`> 1` -> `clothnet_unsupported_version`) |
| `8` | `4` | `u32` | `architecture_id` | `1` (`LearnedOptimizer` width 96, depth 1, MLP 384, input 9, output 3) |
| `12` | `4` | `u32` | `precision` | `0 = f32` (4 bytes/param), `1 = f16` (IEEE 754 binary16, 2 bytes/param) |
| `16` | `4` | `u32` | `input_dim` | `9` |
| `20` | `4` | `u32` | `hidden_dim` | `96` |
| `24` | `4` | `u32` | `mlp_dim` | `384` |
| `28` | `4` | `u32` | `output_dim` | `3` |
| `32` | `4` | `u32` | `depth` | `1` |
| `36` | `4` | `u32` | `param_count` | `113_574` |
| `40` | `12` | `[f32; 3]` | `log_scale_init` | Initial per-axis `log_scale` at substep start (default `[-6.9077554; 3]`, finite, in `[-20.0, 0.0]`) |
| `52` | `4` | `f32` | `rms_eps` | Gradient RMS epsilon (default `1e-8`, `> 0`) |
| `56` | `4` | `f32` | `layernorm_eps` | LayerNorm epsilon (default `1e-5`, `> 0`) |
| `60` | `4` | `u32` | `flags` | Bit 0: `trained_with_rest_dihedrals`; bits 1..31 reserved (`0`) |
| `64` | `32` | `[u8; 32]` | `weights_blake3` | BLAKE3 digest of the raw weight payload bytes (`offset 96..96 + weight_bytes`) |

#### Weight payload (offset 96)

Contiguous row-major tensors in exact layer order (`113,574` parameters total; `454,296` bytes for `f32`, `227,148`
bytes for `f16`, already 4-byte aligned in both cases):

| # | Tensor name | Shape | Elements |
|---|---|---|---|
| 0 | `input_encoder.0.weight` | `[96, 9]` | `864` |
| 1 | `input_encoder.0.bias` | `[96]` | `96` |
| 2 | `input_encoder.2.weight` | `[96, 96]` | `9,216` |
| 3 | `input_encoder.2.bias` | `[96]` | `96` |
| 4 | `block.norm1.weight` | `[96]` | `96` |
| 5 | `block.norm1.bias` | `[96]` | `96` |
| 6 | `block.msg_proj.weight` | `[96, 96]` | `9,216` |
| 7 | `block.msg_proj.bias` | `[96]` | `96` |
| 8 | `block.norm2.weight` | `[96]` | `96` |
| 9 | `block.norm2.bias` | `[96]` | `96` |
| 10 | `block.mlp.0.weight` | `[384, 96]` | `36,864` |
| 11 | `block.mlp.0.bias` | `[384]` | `384` |
| 12 | `block.mlp.2.weight` | `[96, 384]` | `36,864` |
| 13 | `block.mlp.2.bias` | `[96]` | `96` |
| 14 | `output_norm.weight` | `[96]` | `96` |
| 15 | `output_norm.bias` | `[96]` | `96` |
| 16 | `direction_head.0.weight` | `[96, 96]` | `9,216` |
| 17 | `direction_head.0.bias` | `[96]` | `96` |
| 18 | `direction_head.2.weight` | `[3, 96]` | `288` |
| 19 | `direction_head.2.bias` | `[3]` | `3` |
| 20 | `scale_head.0.weight` | `[96, 96]` | `9,216` |
| 21 | `scale_head.0.bias` | `[96]` | `96` |
| 22 | `scale_head.2.weight` | `[3, 96]` | `288` |
| 23 | `scale_head.2.bias` | `[3]` | `3` |
| | **Total** | | **113,574** |

#### Provenance trailer (immediately after weight payload)

| Field | Type | Meaning |
|---|---|---|
| `dataset_manifest_blake3` | `[u8; 32]` | BLAKE3 hash of the `dataset-manifest.ron` used to train this checkpoint (all-zero allowed only for seeded-random test fixtures, marked `license = "test-seeded-random"`). |
| `train_steps` | `u64` | Optimizer steps completed (`0` for seeded-random test fixtures). |
| `train_seed` | `u64` | PRNG seed of weight initialization and episode sampler. |
| `license` | string (`u32 len` + UTF-8 + 4-byte pad) | Must be `"Regia-owned"`, `"CC0-1.0"`, or `"test-seeded-random"`. Any other value is refused on shipping load (`clothnet_invalid`). |
| `notes` | string (`u32 len` + UTF-8 + 4-byte pad) | Optional human-readable training summary (`<= 1,024` bytes). |

**Content hash and verification:** the `model.blake3` field in `.garment.ron` / `.garment.bin` is the **BLAKE3
digest of the entire `.clothnet.bin` file**. On load, `ClothNetWeights::from_bytes` validates:
1. Magic `"RCLN"`, `format_version == 1` (`> 1` -> `clothnet_unsupported_version`).
2. Exact architecture fields (`architecture_id == 1`, `9 / 96 / 384 / 3 / 1 / 113,574`) and `precision` (`0` or `1`).
3. Every weight float is finite (no NaN or Inf).
4. `weights_blake3` matches the weight payload bytes.
5. Trailer length matches EOF exactly (no truncation, no trailing bytes).
6. When referenced by a garment asset, the full-file BLAKE3 matches `model.blake3` (else `clothnet_hash_mismatch`).

### Error codes of the follow-up formats

A malformed `.garment.bin` answers `garment_asset_invalid` and a newer one `garment_unsupported_version`.

| Code | When |
|---|---|
| `clothnet_invalid` | Malformed `.clothnet.bin`, wrong architecture/precision, non-finite weight, bad `weights_blake3`, or disallowed license tag. |
| `clothnet_unsupported_version` | `.clothnet.bin` version is newer than `1`. |
| `clothnet_hash_mismatch` | Loaded `.clothnet.bin` full-file BLAKE3 does not match `model.blake3` in the garment asset. |
