# Foliage dynamics: `.plantdyn.ron` v1 and `.plantdyn.bin` v1

Spec 141 § 3, § 8.1, § 11.2 (ADR-10904, ADR-10974). Two new file families in format batch 4: the source
document a project keeps (`plantdyn-ron`) and the cooked modal model the run time reads (`plantdyn-bin`). Readers:
`regia_render::foliage_dynamics::{PlantDynSource, PlantDynamics}`. Cook:
`regia_asset_pipeline::plant_dynamics::cook_plant_dynamics`. Agent: `foliage.plant { asset }`
([agents/foliage-dynamics.md](../../book/agents/foliage-dynamics.md)). Fuzz targets `plantdyn-ron` and
`plantdyn-bin`; corpus `plantdyn-ron/v1.ron` and `plantdyn-bin/v1.bin`; `regia upgrade-project`
checks a v1 file and refuses any other version.

## `.plantdyn.ron` v1

RON. `format_version` is read before the typed parse, so a newer file is refused by its version
(`plantdyn_version`). Unknown fields are refused at every depth (`plantdyn_parse`).

```ron
(
    format_version: 1,
    mesh: "plants/reed.glb",          // the mesh the dynamics bind (project-relative)
    binding: Skin(skin: 0),          // PlantExport | Skin(skin: u32) | AutoRig(root: Option<(f32, f32, f32)>)
    preset: "reed",                  // one of the names below
    bone_budget: 32,                 // 1..=256, default 64
    modes: 8,                        // 1..=16, default 16
    skeleton: [                      // optional: an explicit skeleton, parent first; empty = from `binding`
        (parent: None, branch: 0, pivot: (0.0, 0.0, 0.0), tip: (0.0, 0.6, 0.0), radius_m: 0.012),
        (parent: Some(0), branch: 0, pivot: (0.0, 0.6, 0.0), tip: (0.05, 1.2, 0.0), radius_m: 0.008),
    ],
    overrides: [                     // optional: scales per bone group (each defaults to 1)
        (bones: [1], stiffness_scale: 0.8, mass_scale: 1.0, damping_scale: 1.5, drag_scale: 1.2),
    ],
)
```

| Field | Rule |
|---|---|
| `binding` | `PlantExport`: the spec 68 export's skeleton; its `_WIND` / `_WIND_PIVOT` attributes ([plant-wind.md](plant-wind.md), layout 1) bind the vertices. `Skin`: a glTF skin. `AutoRig`: the static-mesh auto-rig (spec 141 § 9.1). |
| `preset` | One of `shrub`, `broadleaf_tree`, `conifer`, `grass_clump`, `reed`, `fern`, `dense_shrub`, `broadleaf_sapling`, `palm`, `bamboo`, `dead_tree`, `crop`; another name is `foliage_unknown_preset`. Presets are looked up by name, so adding one is not a format change. |
| `skeleton` | At most 256 bones (`foliage_rig_too_large`); a parent has a lower index; finite points; non-zero length; positive radius. Bones that share `branch` form one branch (a bone whose parent is on another branch starts a lateral). When present, it wins over `binding` and its joints are kept as written. |
| `overrides` | Scales in (0, 1000]; `bones` must name existing bones. |

Writing (`PlantDynSource::to_ron_string`) emits every field in this order; write, read, write gives the same bytes.

## `.plantdyn.bin` v1

Little-endian, fixed layout, no padding, no compression. `B` bones (1..=256), `K` modes (1..=16, at most `2B`), `S`
wind sample points (1..=4), `G` cluster groups (0..=8, at least 1 when there are clusters), `C` clusters, `V`
vertices. Arrays are mode-major where they have a mode axis. The reader checks every count against the bytes left
before it allocates, every index against its table, every float for finiteness, and refuses trailing bytes.

| Field | Type | Meaning |
|---|---|---|
| magic | `RPDY` | |
| version | u32 | 1 |
| preset | u8 length, UTF-8 (≤ 64 bytes) | the preset name |
| drag_coefficient, reconfiguration_exponent, leaf_width_m, alpha_max_rad, modulus_of_rupture_pa | 5 × f32 | the preset's run-time constants (`alpha_max_rad` > 0) |
| breakable | u8 | 0 or 1 |
| bones, modes, samples, groups | u16, u8, u8, u8 | `B`, `K`, `S`, `G` |
| clusters, vertices | u32, u32 | `C`, `V` |
| total_mass_kg | f32 | |
| cylinder | f32×3 base, f32 radius, f32 height | vertical bounding cylinder from the root |
| sample_points | `S` × f32×3 | root, mid trunk, lower crown, upper crown |
| bones | `B` × (u16 parent (0xFFFF root, else lower index), f32×3 pivot, f32×3 tip, f32×3 axis0, f32 radius_m, f32 capsule_radius_m, f32 mass_kg, f32 stiffness, f32 drag_area_m2, f32×3 center_of_pressure, f32 section_modulus_m3, u8 sample, u8 depth) | `axis0` unit and perpendicular to the bone; `axis1 = dir × axis0`; `depth` = parent's + 1; capsule ≥ radius |
| modes | `K` × (f32 omega, f32 zeta, f32×3 participation) | `ω > 0`, `ζ ∈ [0, 2]`; `Γ_k` per axis for base excitation |
| angle_shapes | `K·B` × f32×2 | `φ_k(b)`, index `k·B + b` |
| displacement_shapes | `K·B` × f32×3 | tip displacement per unit `q_k` |
| wind_projections | `K·S` × f32×3 | `W_k,s`, index `k·S + s` |
| residual | `B·S` × f32×6 | `R_b,s`, index `b·S + s`: two rows (the bone's angles) of three columns (force x, y, z) |
| cluster_group | `C` × u8 | each cluster's group (< `G`), in the meshlet mesh's cluster order |
| mode_bounds | `G·K` × f32 | `m_g,k` ≥ 0, index `g·K + k` |
| binding | `V` × (u16 bone, u8 parent_weight) | one per vertex of the bound mesh; weight 0..=255 for 0..=1 |

The displayed joint angles are `α(b) = Σ_k φ_k(b) q_k + Σ_s R_b,s F_s`; each joint rotates by
`α0 axis0 + α1 axis1` about its rest pivot, composed along the chain (spec 141 § 4.3). A group's motion radius is
`Σ_k |q_k| m_g,k`. This term excludes static-residual loads, contact corrections and flutter.
The cook tests containment through 0.5 rad joint angles; it does not establish a bound for arbitrary
large rotations. The stored group table remains conservative relative to the 2× tightness target
(2.1–3.5× on the tested wind states; ADR-10974 item 12). Rendering with a bone buffer can compute
tighter pose-based cluster bounds without changing this file layout.

Error codes: `foliage_not_a_plant` (no `RPDY` magic, or no `format_version` in a source), `plantdyn_version`,
`plantdyn_parse`, `foliage_rig_too_large`, `foliage_unknown_preset`, `plantdyn_invalid` (the message names the
field).
