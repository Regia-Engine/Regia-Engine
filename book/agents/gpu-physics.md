# GPU physics tier 1

Tier-1 GPU physics (`regia_phys_gpu`, `docs/specs/146-gpu-physics.md`, ADR-15690, ADR-15740,
ADR-15780, ADR-16922, ADR-16948) simulates non-authoritative visual rigid bodies (debris, props, particles) on GPU
compute shaders or on the `regia_phys_core` `Mode::Fast` CPU fallback through one public API.
The feature `experimental_gpu_physics` is **off by default** on `regia`, `regia_phys_gpu`, and
`regia_agent`; default builds do not compile `regia_phys_gpu`.

## Lockstep guard

Lockstep and authoritative simulation worlds refuse GPU bodies unconditionally:

- `Mode::Strict` (`regia_phys_core::Mode::Strict`)
- `regia_detsim` worlds (`WorldAuthority::DetSim`)
- Partner-game authoritative simulation worlds (`WorldAuthority::PartnerGameSim`)

On any lockstep world:

- `gpu_physics.status` succeeds (never errors) and reports `mode: "off"`,
  `reason: "lockstep_refused"`, `body_cap: 0`, `solver: "xpbd_colored_gs"`,
  `lockstep_refused: true`, and `buffer_creations: 0`.
- Every mutating and query method (`gpu_physics.set_mode`, `gpu_physics.tag_body`,
  `gpu_physics.untag_body`, `gpu_physics.cast_rays`, `gpu_physics.shape_cast_batch`,
  `gpu_physics.overlap_batch`, `gpu_physics.take_results`, `gpu_physics.take_impulses`) returns
  the typed error code `lockstep_refused` without allocating any GPU buffer.
- Hashed / authoritative ray queries always stay on the CPU `regia_phys_core` query path
  (`GpuPhysicsTier::cast_ray_hashed`) and never increment `gpu_queries`.
- `play.expect` exposes the `"GpuPhysics"` resource snapshot so automated playtests can assert
  lockstep refusal and zero-readback invariants.

## Zero-readback instanced debris draw

`regia_render::PoseInstancedPass` (`GraphSlot::AfterOpaque`, shader
`crates/regia_render/shaders/pose_instanced.wgsl`) binds `GpuBodyBuffers::position()` and
`GpuBodyBuffers::orientation()` directly as read-only vertex-stage storage buffers on the shared
`RenderDevice`. No staging buffer is created and zero GPU-to-CPU pose copies occur per frame
(`staging_copies == 0`, `draw_staging_copies == 0`). Freed slots (`u32::MAX`) are compacted out
of the active dense range `[0..occupied_slots)` and are never drawn.

## Per-platform picker and CPU fallback

`regia_phys_gpu::picker` classifies the active `wgpu::Adapter` into one of the platform rows below.
The row supplies the frame budget and the default settings; a recorded measurement of the adapter
itself decides between `"gpu"` and `"cpu"` under `RequestedMode::Auto`.

| Platform (`platform` field) | Bar for `gpu` under `auto` | Substeps | `max_gs_colors` | Smallest accepted count | Pipeline |
|---|---|---|---|---|---|
| `linux_discrete` | 100,000 bodies in 16.6 ms | 2 | 32 | 2,000 | `baseline`; `subgroup` allowed |
| `windows_discrete` | 100,000 bodies in 16.6 ms | 2 | 32 | 2,000 | `baseline`; `subgroup` allowed |
| `steam_deck` | 8,000 bodies in 16.6 ms | 2 | 32 | 8,000 | `baseline`; `subgroup` allowed |
| `macos_metal` | 100,000 bodies in 16.6 ms | 2 | 32 | 2,000 | `baseline` |
| `ios_metal` | 2,000 bodies in 33.3 ms | 1 | 8 | 2,000 | `baseline` |
| `android_mali` | 2,000 bodies in 33.3 ms | 1 | 8 | 2,000 | `baseline` |
| `android_adreno` | 2,000 bodies in 33.3 ms | 1 | 8 | 2,000 | `baseline` |
| `lavapipe` | always `cpu` | 1 | 8 | none | `baseline` |
| `unknown` | always `cpu` | 1 | 8 | none | `baseline` |

`auto` applies these rules in order:

1. No compute support, or fewer storage buffers or invocations than the baseline shaders need:
   `cpu`, `reason: "compute_unavailable"`.
2. `lavapipe`, `unknown`, or no recorded measurement for this adapter: `cpu`,
   `reason: "platform_default"`. Another adapter's entry never applies: a Mali entry says nothing
   about Adreno, and a desktop card's entry says nothing about the laptop part.
3. A recorded time covers only the same or cheaper settings. Asking for more substeps or colors than
   were measured counts as unmeasured.
4. The largest recorded count that holds the budget becomes the body cap. A missed bar therefore
   lowers the default count for that device. When no recorded count holds the budget, or the count
   falls below the smallest accepted count, the result is `cpu`, `reason: "over_budget"`.
5. The cap is lowered further when the largest storage buffer cannot hold the contact list. One full
   frame stores 4,096 bytes of contacts per body in one buffer, so a 128 MiB limit allows 32,768
   bodies and a 256 MiB limit allows 65,536.

`mode: "gpu"` skips rules 2 to 4 and reports `reason: "forced"`. `GpuPhysicsConfig` overrides the
mode, the body cap, the substeps, the colors and the frame budget; `disable_subgroups` keeps the
baseline pipeline on every adapter. Under `auto`, a body cap override can lower the measured count
but not raise it.

`MEASURED_DEVICES`, the list compiled into the engine, is currently empty, so **`auto` selects `cpu`
on every device**. See [Measured devices](#measured-devices) for the recorded times and the reason.

When `"cpu"` is active, tagged bodies step through `regia_phys_core::World` in `Mode::Fast` under
the same frame lifecycle (`begin_frame`, `step_active_frame`, `end_frame`, `step_frame`). When
`"gpu"` is active, tagged bodies are disabled in the CPU world (`World::disable_body`, awake-set
count = 0, `double_stepped == 0`). Mode switches requested mid-frame take effect at the next
frame boundary after the active path finishes and commits the GPU-to-CPU or CPU-to-GPU pose
handoff while preserving exact IEEE-754 shape, mass, and `(BodyId, generation)` bits.

## CPU obstacle coupling and one-frame-late impulse ring

CPU simulation bodies (vehicles, characters, dynamic or kinematic props stepped by
`regia_phys_core::World`) can be registered as kinematic obstacles in the GPU tier via
`GpuPhysicsTier::{register_cpu_obstacle, sync_cpu_obstacles, upload_cpu_obstacles}`:

- Obstacles occupy dense GPU slots with `flags.body_type = BODY_TYPE_KINEMATIC` (`1`) and
  `inv_mass_inertia = 0`, and are never integrated on the GPU.
- A body already simulated by the GPU tier is never uploaded a second time.
- Contacts between a GPU dynamic body and a kinematic obstacle apply the XPBD impulse to the GPU
  dynamic body only and append the equal-and-opposite reaction record
  `{ body, generation, impulse, point, frame }` into the double-buffered impulse ring.
- Records are read back **one frame late** via `gpu_physics.take_impulses` (`frame` equals the
  step that produced the contact). Calling `apply_gpu_impulses` inside the producing step returns
  `results_not_ready` and leaves CPU velocities unchanged.
- Applying impulses on a `Mode::Fast` world validates `(body, generation)` and drops any record
  whose body was destroyed or recycled. Impulses never enter core snapshots, `StateHash`, or
  replays; lockstep worlds refuse `apply_gpu_impulses` with `lockstep_refused`.

## Batched non-authoritative GPU queries

`gpu_physics.cast_rays`, `gpu_physics.shape_cast_batch`, and `gpu_physics.overlap_batch` evaluate
non-authoritative query batches against the latest completed GPU LBVH (and uploaded static BVH)
and immediately return `{ "token": "<id>" }`:

- Results are available on the **next** frame (`N + 1`) via `gpu_physics.take_results`.
- Reading a token on its submission frame returns `results_not_ready` without consuming the token.
- Reading a forged or already-consumed token returns `unknown_token`.
- Authoritative or hashed gameplay rays must stay on `regia_phys_core` on the CPU.

## Agent methods

All nine tier-1 methods are registered on the dispatcher:

- `gpu_physics.status`
- `gpu_physics.set_mode`
- `gpu_physics.tag_body`
- `gpu_physics.untag_body`
- `gpu_physics.cast_rays`
- `gpu_physics.shape_cast_batch`
- `gpu_physics.overlap_batch`
- `gpu_physics.take_results`
- `gpu_physics.take_impulses`

### `gpu_physics.status`

Read-only status query. Never errors on a lockstep world. Returns active `mode`
(`"gpu"`, `"cpu"`, or `"off"`), `reason`, `body_cap`, `solver` (`"xpbd_colored_gs"`),
`platform`, `pipeline` (`"baseline"` or `"subgroup"`), `occupied_slots`, `staging_copies`,
`buffer_creations`, `gpu_dispatches`, `cpu_steps`, `double_stepped`, `lockstep_refused`, and
optional `draw_staging_copies` / `draw_last_instances` when a `PoseInstancedHandle` is attached.

Errors: none on any world; `bad_params` only when `params` is neither an object nor absent.

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "gpu_physics.status",
  "params": {}
}
```

### `gpu_physics.set_mode`

Switches execution mode between `"auto"`, `"gpu"`, and `"cpu"`. Refused on lockstep worlds
(`lockstep_refused`) and refused with `compute_unavailable` when forcing `"gpu"` without a
compute device.

Errors: `lockstep_refused`, `bad_params`, `compute_unavailable`.

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "gpu_physics.set_mode",
  "params": {
    "mode": "cpu"
  }
}
```

### `gpu_physics.tag_body`

Tags a dynamic or kinematic body `{ body, generation }` into the dense tier-1 SoA layout and
returns `{ "slot": <u32> }`.

Errors: `lockstep_refused`, `bad_params`, `shape_unsupported`, `body_cap`, `unknown_body`.

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "gpu_physics.tag_body",
  "params": {
    "body": 0,
    "generation": 0
  }
}
```

### `gpu_physics.untag_body`

Removes `{ body, generation }` from the dense tier-1 SoA layout, re-enables CPU stepping in
`Mode::Fast`, and returns `{ "ok": true }`.

Errors: `lockstep_refused`, `bad_params`, `unknown_body`.

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "gpu_physics.untag_body",
  "params": {
    "body": 0,
    "generation": 0
  }
}
```

### `gpu_physics.cast_rays`

Submits a batch of non-authoritative rays against the latest completed BVH and returns
`{ "token": "<id>" }` for consumption on frame N+1. Refused on lockstep worlds
(`lockstep_refused`).

Errors: `lockstep_refused`, `bad_params`, `body_cap`.

```json
{
  "jsonrpc": "2.0",
  "id": 5,
  "method": "gpu_physics.cast_rays",
  "params": {
    "rays": [
      { "origin": [0.0, 0.0, -5.0], "direction": [0.0, 0.0, 1.0], "max_distance": 10.0, "mask": 4294967295 }
    ]
  }
}
```

### `gpu_physics.shape_cast_batch`

Submits a batch of non-authoritative shape casts (`sphere`, `capsule`, or `box`) along
`displacement` and returns `{ "token": "<id>" }` readable on frame N+1.

Errors: `lockstep_refused`, `bad_params`, `body_cap`.

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "gpu_physics.shape_cast_batch",
  "params": {
    "casts": [
      {
        "shape": { "kind": "box", "half_extents": [0.5, 0.5, 0.5] },
        "transform": { "position": [-3.0, 0.0, 0.0], "orientation": [0.0, 0.0, 0.0, 1.0] },
        "displacement": [4.0, 0.0, 0.0]
      }
    ]
  }
}
```

### `gpu_physics.overlap_batch`

Submits a batch of AABB or sphere overlap volumes and returns `{ "token": "<id>" }` readable on
frame N+1. Each query result carries a sorted, capped `slots` array and `truncated` flag.

Errors: `lockstep_refused`, `bad_params`, `body_cap`.

```json
{
  "jsonrpc": "2.0",
  "id": 7,
  "method": "gpu_physics.overlap_batch",
  "params": {
    "queries": [
      { "aabb": { "min": [-0.5, -0.5, -0.5], "max": [0.5, 0.5, 0.5] }, "max_hits": 16 },
      { "sphere": { "center": [2.0, 0.0, 0.0], "radius": 1.0 }, "max_hits": 16 }
    ]
  }
}
```

### `gpu_physics.take_results`

Consumes `{ "token": "<id>" }` on frame N+1 and returns `{ "ready": true, "kind": ..., "hits": [...] }`.
Calling on frame N returns `results_not_ready`; calling with a forged or already-consumed token
returns `unknown_token`. The 256 newest batches are kept: the token of an older batch nobody took is
`unknown_token` too.

Errors: `lockstep_refused`, `bad_params`, `results_not_ready`, `unknown_token`.

```json
{
  "jsonrpc": "2.0",
  "id": 8,
  "method": "gpu_physics.take_results",
  "params": {
    "token": "q_1"
  }
}
```

### `gpu_physics.take_impulses`

Drains the oldest one-frame-late kinematic impulse batch
`{ "frame": <u64>, "impulses": [ { "body", "generation", "impulse": [3], "point": [3] } ] }`.
Never mutates core physics state; refused on lockstep worlds (`lockstep_refused`).

Errors: `lockstep_refused`; `bad_params` when `params` is neither an object nor absent.

```json
{
  "jsonrpc": "2.0",
  "id": 9,
  "method": "gpu_physics.take_impulses",
  "params": {}
}
```

### `play.expect` lockstep and zero-readback row

Assert lockstep refusal and zero GPU buffer allocations (or zero pose staging copies in GPU mode)
against the `"GpuPhysics"` resource snapshot:

```json
{
  "jsonrpc": "2.0",
  "id": 10,
  "method": "play.expect",
  "params": {
    "assertions": [
      {
        "name": "lockstep_mode_is_off",
        "condition": { "resource": "GpuPhysics", "path": "mode", "op": "eq", "value": "off" }
      },
      {
        "name": "lockstep_reason_is_refused",
        "condition": { "resource": "GpuPhysics", "path": "reason", "op": "eq", "value": "lockstep_refused" }
      },
      {
        "name": "lockstep_allocates_zero_buffers",
        "condition": { "resource": "GpuPhysics", "path": "buffer_creations", "op": "eq", "value": 0 }
      }
    ]
  }
}
```

## Parameters

| Parameter | Method(s) | Type | Required | Description |
|---|---|---|---|---|
| `mode` | `gpu_physics.set_mode` | string | yes | Target tier-1 mode: `"auto"`, `"gpu"`, or `"cpu"`. |
| `body` | `gpu_physics.tag_body`, `gpu_physics.untag_body` | integer | yes | Core physics `World` body index (`u32`). |
| `generation` | `gpu_physics.tag_body`, `gpu_physics.untag_body` | integer | yes | Core physics `World` body generation (`u32`). |
| `rays` | `gpu_physics.cast_rays` | array | yes | List of `{ origin: [3], direction: [3], max_distance, mask? }` ray queries. |
| `casts` | `gpu_physics.shape_cast_batch` | array | yes | List of `{ shape, transform, displacement, mask? }` shape-cast queries. |
| `queries` | `gpu_physics.overlap_batch` | array | yes | List of `{ aabb \| sphere, max_hits?, mask? }` overlap queries. |
| `token` | `gpu_physics.take_results` | string | yes | Opaque query batch token returned on frame N. |

## Error codes

| Code | RPC | Meaning |
|---|---|---|
| `bad_params` | invalid params | Missing, wrong-typed, or out-of-range parameter, unknown `mode`, or attempting to tag a static body. |
| `body_cap` | invalid params | Tagging or query batch output would exceed the configured tier-1 body or storage-buffer cap. |
| `compute_unavailable` | unsupported | `mode: "gpu"` was forced without a compute-capable GPU device or without `experimental_gpu_physics`. |
| `lockstep_refused` | invalid request | The world is lockstep (`Mode::Strict`, `regia_detsim`, or partner-game authoritative sim). Zero GPU buffers are allocated. |
| `results_not_ready` | invalid params | `gpu_physics.take_results` (or same-frame impulse apply) was called before frame N+1. |
| `shape_unsupported` | invalid params | Body shape is unsupported on tier-1 GPU physics (only sphere, capsule, and convex hulls with at most 64 vertices are accepted). |
| `unknown_body` | not found | `{ body, generation }` does not match a live (or currently tagged) body in the core physics `World`. |
| `unknown_token` | not found | `gpu_physics.take_results` token does not match any pending batch or was already consumed. |

## Measured devices

`phys_gpu_frame_bench` times one full frame (integrate, broadphase, contacts, coloring, solve,
sleep) with GPU timestamps on a scene of scattered debris: about 8 overlaps per body, 406,839 pairs
at 100,000 bodies, with 8 solver iterations. All runs below used the baseline
pipeline.

These times come from **earlier solver revisions**. The solver has changed since, so they are
evidence of scale, not entries in `MEASURED_DEVICES`. The last column is the state on the current
solver.

| Device | Backend | Bodies | Frame (ms) | Substeps / colors | Bar | On the current solver |
|---|---|---|---|---|---|---|
| GeForce RTX 5080 | Vulkan, Linux | 100,000 | 5.133 | 2 / 32 | held (16.6 ms) | to be measured |
| GeForce RTX 5090 | Vulkan, Linux | 100,000 | 9.760 | 2 / 32 | held (16.6 ms) | to be measured |
| Arc Pro B65 | Vulkan, Linux | 100,000 | 23.018 | 2 / 32 | **missed** (16.6 ms) | to be measured |
| Apple M5 | Metal, macOS | 100,000 | 43.761 | 2 / 32 | **missed** (16.6 ms) | to be measured |
| Apple M5 | Metal, macOS | 10,000 | 5.023 | 2 / 32 | below the bar's count | to be measured |
| Mali-G715 (Pixel 9 Pro) | Vulkan, Android | 2,000 | 7.766 (peak) | 1 / 8 | held (33.3 ms) | to be measured |
| Steam Deck | Vulkan, Linux | 8,000 | not measured | 2 / 32 | open (16.6 ms) | to be measured |
| Adreno | Vulkan, Android | 2,000 | not measured | 1 / 8 | open (33.3 ms) | to be measured |
| iPhone, iPad | Metal, iOS | 2,000 | not measured | 1 / 8 | open (33.3 ms) | to be measured |

The Mali row comes from `phys_gpu_speed_bench` (falling debris scene), the others from
`phys_gpu_frame_bench`.

The bench holds only 64 static pairs and therefore stores about 2,048 bytes of contacts per body,
half of what the runtime tier reserves. A 100,000-body bench run fits a 256 MiB buffer; the runtime
tier at that limit stops at 65,536 bodies.

To measure a device and find the largest count within its budget:

```bash
REGIA_BENCH_REVISION=$(git rev-parse HEAD) cargo run --locked --release -p regia_phys_gpu \
  --features experimental_gpu_physics --bin phys_gpu_frame_bench -- \
  --budget-ms 16.6 --find-max 10000 100000
```

Use `--substeps 1 --colors 8 --budget-ms 33.3 --find-max 2000` on a phone. The bench prints the
adapter, driver, settings, `HOLDS` or `MISSES` per count, and `max_bodies_within_budget`. Copy those
values into a `DeviceMeasurement`: add it to `MEASURED_DEVICES`, or call
`PlatformPickerTable::record_device` to try it in one game.

`GpuPhysicsTier::step_frame` in `gpu` mode integrates and sleeps bodies but does not run contacts;
`GpuPhysicsTier::step_gpu_frame` runs the full measured frame. Until `step_frame` runs contacts, a
device entry would trade the CPU path's collisions for speed, so none is compiled in.

## Verification

- `cargo test -p regia_phys_gpu`
- `cargo test -p regia_phys_gpu --test platform_table --test platform_defaults`
- `cargo test -p regia_phys_gpu --features experimental_gpu_physics --test platform_defaults`
- `cargo test -p regia_phys_gpu --features experimental_gpu_physics -- --test-threads=1`
- `cargo test -p regia_phys_gpu --features experimental_gpu_physics --test coupling_queries_acceptance -- --test-threads=1`
- `cargo test -p regia_render --lib pose_instanced`
- `cargo test -p regia_agent --test gpu_phys_render_fallback`
- `cargo test -p regia_agent --test gpu_phys_coupling_queries`
- `cargo test -p regia_agent --features experimental_gpu_physics --test gpu_phys_coupling_queries`
