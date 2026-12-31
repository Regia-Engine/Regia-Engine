# Authoring spring-bone setups (`.spring.ron`)

<!-- index: Spring bones -->
<!-- index: .spring.ron | see: Spring bones -->

Out-of-process tools and sibling apps author secondary motion (hair, tails, ribbons, antennae,
cloth strips) by writing `.spring.ron` documents next to a rig's mesh or anywhere under `assets/`.
The asset pipeline validates and cooks `.spring.ron` files into canonical v2 `SpringBoneSetup`
assets, and the runtime solver enforces per-joint cone and twist angle limits deterministically
inside the fixed Verlet step (ADR-15797, ADR-15980).

## Format versions

| Version | Status | Behavior |
|---|---|---|
| `1` | Legacy (supported) | Chains, colliders, fixed step rate, and LOD tiers. No `joint_limits` field. Migrates in memory to v2 with empty `joint_limits` and simulates bit-identically to the v1 solver. |
| `2` | Current (`SPRING_FORMAT_VERSION = 2`) | Adds optional `joint_limits: Vec<SpringJointLimit>` per chain (`cone_half_angle`, `twist_min`, `twist_max`, all in radians), and optional `tuning` (frequency in Hz and damping ratio), `stretch` and `root_travel` per chain (ADR-16722). |
| `0` or `>= 3` | Rejected | Loaders and the cook return `spring_unknown_version`. |

A file declaring `format_version: 1` that contains non-empty `joint_limits` is rejected as a
mislabelled v1 document (`spring_invalid`); so is a v1 file that uses `tuning`, `stretch` or
`root_travel`. Use `regia upgrade-project --write` to migrate v1 files on disk to v2.

## File schema and units

Every field except `name`, `joints`, `joint` (inside `joint_limits` and `colliders`), and `shape`
has a default. Angles are in **radians**, lengths and radii in **metres**, gravity acceleration in
**m/s²**, and step rates in **Hz**.

```ron
(
    format_version: 2,
    step_hz: 60.0,
    lod: (
        reduced_distance: 12.0,
        reduced_step_hz: 30.0,
        freeze_distance: 40.0,
    ),
    chains: [(
        name: "ponytail",
        joints: ["tail_0", "tail_1", "tail_2"],
        stiffness: 0.15,
        damping: 0.1,
        gravity_dir: (0.0, -1.0, 0.0),
        gravity_power: 9.81,
        hit_radius: 0.02,
        colliders: ["head", "neck"],
        enabled: true,
        joint_limits: [
            (
                joint: "tail_0",
                cone_half_angle: Some(0.6),
                twist_min: Some(-0.25),
                twist_max: Some(0.25),
            ),
            (
                joint: "tail_1",
                cone_half_angle: Some(0.9),
            ),
        ],
    )],
    colliders: [
        (name: "head", joint: "head", offset: (0.0, 0.08, 0.0), shape: Sphere(radius: 0.11)),
        (name: "neck", joint: "neck", shape: Capsule(radius: 0.05, tail: (0.0, 0.1, 0.0))),
    ],
)
```

### Root (`SpringBoneSetup`)

| Field | Type | Default | Constraints |
|---|---|---|---|
| `format_version` | `u32` | required (`1` or `2`) | Must be `1` or `2`; `0` or `> 2` is rejected. |
| `step_hz` | `f32` | `60.0` | Finite and `> 0.0`. |
| `lod` | `SpringLod` | `(0.0, 30.0, 0.0)` | `reduced_step_hz` finite and `> 0.0`; distances finite and `>= 0.0`. `0.0` disables a tier. |
| `chains` | `Vec<SpringChain>` | `[]` | Unique non-empty chain names. |
| `colliders` | `Vec<SpringCollider>` | `[]` | Unique non-empty collider names. |

### Chain (`SpringChain`)

| Field | Type | Default | Constraints |
|---|---|---|---|
| `name` | `String` | required | Non-empty, unique across `chains`. |
| `joints` | `Vec<String>` | required | At least 2 non-empty, unique joint names, ordered root to tip (each the skeleton child of the previous). |
| `stiffness` | `f32` | `0.2` | Finite in `0.0..=1.0`. `1.0` keeps the animated pose; `0.0` is a free rope. |
| `damping` | `f32` | `0.1` | Finite in `0.0..=1.0` (velocity lost per fixed step). |
| `gravity_dir` | `(f32, f32, f32)` | `(0.0, -1.0, 0.0)` | Finite world direction (normalized on use). |
| `gravity_power` | `f32` | `0.0` | Finite acceleration in m/s² (`9.81` is Earth gravity). |
| `hit_radius` | `f32` | `0.0` | Finite and `>= 0.0`, metres. |
| `colliders` | `Vec<String>` | `[]` | Every name must match an entry in `colliders`. |
| `enabled` | `bool` | `true` | Disabled chains show the animated pose. |
| `joint_limits` | `Vec<SpringJointLimit>` | `[]` | Format v2 only; omitted on write when empty. |
| `tuning` | `Option<SpringTuning>` | `None` | Format v2 only. `Some((frequency_hz: …, damping_ratio: …))`: `frequency_hz` finite and `> 0.0`, `damping_ratio` in `0.0..=100.0`. Replaces `stiffness` and `damping`. |
| `stretch` | `f32` | `0.0` | Format v2 only. `0.0..=0.9`: share of its length each bone may lengthen or shorten by. |
| `root_travel` | `f32` | `0.0` | Format v2 only. Finite and `>= 0.0`, metres the first joint may leave its animated position. |

### Joint limit (`SpringJointLimit`)

| Field | Type | Default | Constraints |
|---|---|---|---|
| `joint` | `String` | required | Non-empty, unique within `joint_limits`, and present in `chain.joints`. |
| `cone_half_angle` | `Option<f32>` | `None` | Finite radians in `0.0..=PI`. Clamps the bone segment direction into a cone around its animated rest direction in the parent's simulated frame while preserving bone length. |
| `twist_min` | `Option<f32>` | `None` | Finite radians in `-PI..=PI`. Minimum twist about the joint's local bone axis relative to bind orientation. |
| `twist_max` | `Option<f32>` | `None` | Finite radians in `-PI..=PI`, `>= twist_min` when both are set. Maximum twist about the joint's local bone axis. |

### Collider (`SpringCollider`)

| Field | Type | Default | Constraints |
|---|---|---|---|
| `name` | `String` | required | Non-empty, unique across `colliders`. |
| `joint` | `String` | required | Non-empty skeleton joint name (use a body bone, not a simulated chain bone). |
| `offset` | `(f32, f32, f32)` | `(0.0, 0.0, 0.0)` | Finite joint-local offset in metres. |
| `shape` | `ColliderShape` | required | `Sphere(radius: f32)` (`radius >= 0.0`, finite) or `Capsule(radius: f32, tail: (f32, f32, f32))` (`radius >= 0.0`, finite `tail`). |

## Validation and error codes

Both `regia cook` (via `regia_asset_pipeline::spring_cook`) and `SpringBoneSetup::from_ron_str`
validate every file without panicking. Cook errors carry stable lowercase codes:

| Code | Meaning |
|---|---|
| `spring_io` | Source file could not be read from disk. |
| `spring_parse` | File is not valid UTF-8 or has a RON syntax/type error. |
| `spring_unknown_version` | `format_version` is `0` or greater than `SPRING_FORMAT_VERSION` (`2`). |
| `spring_invalid` | Structural or range violation (unknown collider, duplicate name, `< 2` joints, out-of-range angle, inverted `twist_min > twist_max`, negative radius, non-finite float, or a v1 file that uses a v2 field). |
| `spring_serialize` | Canonical v2 serialization failed while cooking. |

To check joint names and parent-child hierarchy against a specific skeleton inside a desktop tool,
call `regia_asset_pipeline::spring_cook::validate_spring_against_skeleton(&setup, &skeleton)`.

## Importing and cooking

Place the authored `.spring.ron` anywhere under `assets/` (conventionally next to the rig, such as
`assets/rigs/hero.glb.spring.ron`) and run `regia cook`:

- The pipeline records importer `"spring_ron"` in the `.meta` sidecar and cooks the validated
  canonical v2 RON bytes under type path `regia_animation::SpringBoneSetup`.
- Format v1 inputs cook cleanly to canonical v2 without adding fields they lack.
- Any malformed `.spring.ron` fails the cook with a `spring_*` error rather than shipping broken
  data or panicking.

## Inspecting and tuning live

Once loaded onto a rig entity (`SpringBones::new(setup)`), inspect and adjust per-joint limits at
runtime through the agent protocol (see [Spring bones (agents)](../../agents/spring-bones.md)):

- `anim.spring_list` — lists every spring rig, chain, collider, `joint_limits`, and simulated world
  positions.
- `anim.spring_limits_get` — reads limits for a rig, one chain, or one `(chain, joint)`.
- `anim.spring_limits_set` — updates or clears `cone_half_angle`, `twist_min`, and `twist_max` per
  joint without resetting simulation state.
