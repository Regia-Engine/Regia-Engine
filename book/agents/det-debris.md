# Deterministic debris

Two deterministic debris tiers share one API in `regia_phys_core::debris` (ADR-14320), with no
second rigid-body solver:

- **Ballistic tier** (`ChunkCollide::GroundClampOnly`):
  - **Closed-form member** (`eval_closed_form`, `ClosedFormChunk`): pure function of elapsed time
    `t` from spawn draws and a `DebrisFloor`, parameterized by `BallisticParams` and
    `BounceRule` (`ElasticRest`, `StopOnFirstHit`, `NoBounce`, or `Custom(BounceHook)`).
  - **Stepped member** (`step_chunk<S: PoseScalar>`): one step function generic over `F32Scalar`
    (Strict `f32`) and `FixedScalar` (integer mm, mrad, Q10 velocity per tick, gravity rounded
    once per step). `regia_detsim::ballistic::step_debris` delegates to `step_ballistic_velocity`
    with its quadratic-drag parameter set so existing lockstep goldens keep their exact bits.
- **Rigid tier** (`ChunkCollide::Full`):
  - Chunks are ordinary dynamic bodies in the Soft Step `World` (convex hulls, sleeping, bullet
    `continuous` flag for small or fast chunks).
  - **Spawn overlap rule** (`SpawnOverlapRule`): tests every static body in ascending `BodyId`
    order and either relocates the candidate outside static geometry (`RelocateOrDrop`) or drops
    it (`Drop`), so no chunk is created overlapping static geometry.
  - **Quantize-on-store** (`QuantizeGrid`, optional): rounds awake rigid chunk poses and velocities
    onto an integer grid (e.g. `QuantizeGrid::mm_mrad_q10(60.0)`) after each step without waking
    resting piles.
  - **Count cap and lifetime**: evicts in deterministic `RemovalOrder::OldestThenId` (oldest
    `spawn_tick`, then lowest `ChunkId`).
  - **Dirty-cell re-settling**: `DebrisSystem::notify_dirty_cells` wakes sleeping rigid chunks and
    resting stepped ballistic chunks inside modified height-grid cells.

Offline fracture pieces (`FracturePieces`, frozen format `fracture-pieces` v1, magic `RGFRAC01`,
`docs/formats/fracture-pieces.md`) supply convex-hull vertex clouds, local poses and mass or
density cut by an offline fracture tool; no runtime fracturing runs in the engine.

All debris state — chunk records, ages, removal queue, quantized poses and the Soft Step `World`
— implements `DetState` (`Snapshot`) and `StateHash`. `Mode::Strict` and `Mode::Fast` hash alike
after every step.

## Agent methods

| Method | Kind | What it does |
|---|---|---|
| `physics.det_debris_step` | mutating (`play`) | Reset or advance the session's `DebrisSystem`, optionally spawning one rigid or ballistic chunk. |
| `physics.det_debris_state` | read-only (`read`) | Read active chunk counts, sleeping counts, `last_removed`, worst static penetration and `state_hash`. |

### `physics.det_debris_step` parameters

- `reset` (boolean, default `false`): recreate the session world with a static floor at `floor_y`.
- `mode` (`"strict"` | `"fast"`, default `"strict"`): `Mode` used on session creation.
- `max_chunks` (integer `0..=4096`, default `512`): live chunk count cap (`0` = unlimited).
- `lifetime` (number `>= 0`, default `20.0`): default chunk lifetime in seconds (`0` = infinite).
- `quantize` (boolean, default `false`): enable mm/mrad/Q10 quantize-on-store on rigid chunks.
- `floor_y` (number, default `0.0`): static half-space floor height in metres.
- `dt` (number in `(0, 0.25]`, default `1/60`): fixed step size in seconds.
- `steps` (integer `0..=600`, default `1`): ticks to advance.
- `spawn` (object, optional): `{ position: [x, y, z], velocity?: [vx, vy, vz], half_extents?: [hx, hy, hz], lifetime?: number, tier?: "rigid" | "stepped_f32" | "stepped_fixed" | "closed_form" }`.

Invalid parameters answer `det_debris_bad_input` and leave the stored session unchanged.

Session configuration (`mode`, `max_chunks`, default `lifetime`, `quantize`, `floor_y` and `dt`)
is bound on creation or `reset`. Omitted `dt` on later calls uses the session's stored value;
a different explicit `dt` requires `reset`. Fixed-point velocities use that same timestep at
spawn and during motion. Lifetimes must remain finite when converted to `f32`, and positive values
must remain positive after conversion; `dt` must remain
positive with a finite reciprocal after conversion. Vector entries are bounded to ±10,000.
Analytical and stepped motion retain their initial finite state when an advance overflows.

### Example calls

```json
physics.det_debris_step {"reset": true, "mode": "strict", "floor_y": 0.0}
physics.det_debris_step {"steps": 60, "spawn": {"position": [0.0, 2.0, 0.0], "velocity": [1.0, 0.0, 0.0], "tier": "rigid"}}
physics.det_debris_state {}
```

### Results (both methods)

| Key | Type | Meaning |
|---|---|---|
| `present` | boolean | A session has been created. |
| `tick` | integer | Session steps completed (zero before creation). |
| `mode` | string | `strict` or `fast` (`strict` before creation). |
| `quantize` | boolean | Rigid pose quantization enabled. |
| `active_chunks` | integer | Live chunks across all tiers. |
| `awake_rigid` | integer | Awake rigid chunks. |
| `sleeping_rigid` | integer | Sleeping rigid chunks. |
| `last_removed` | integer array | IDs removed in the current tick, in order. Each step starts a fresh list; spawn-only calls can append to it. |
| `max_static_penetration` | number | Deepest rigid/static overlap, meters (zero when separated). |
| `spawn_outcome` | string or null | `spawned`, `dropped_overlap`, `invalid_body`, or null when no spawn was requested; state reads return null. |
| `state_hash` | string | Sixteen lowercase hex digits of the current state hash; all zero before creation. |

`NoBounce` and non-rebounding custom responses slide on the impact plane for the remaining
analytical time. Zero gravity uses linear impact time. Use stepped chunks on floors whose
height varies within a flight arc. Dirty-cell indices count world cells from the low corner;
shared edges/corners wake chunks for any adjacent dirty cell, independently of stored sample
mirroring. Direct stepped helpers require the same tick size used to encode fixed velocities.
