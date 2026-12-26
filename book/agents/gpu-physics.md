# GPU physics tier 1

Tier-1 GPU physics (`regia_phys_gpu`, `docs/specs/146-gpu-physics.md`, ADR-15690, ADR-15740,
ADR-15780) simulates non-authoritative visual rigid bodies (debris, props, particles) on GPU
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
- Every mutating method (`gpu_physics.set_mode`, `gpu_physics.tag_body`,
  `gpu_physics.untag_body`) returns the typed error code `lockstep_refused` without allocating
  any GPU buffer.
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

`regia_phys_gpu::picker` classifies the active `wgpu::Adapter` into one of the shipping platform
rows before choosing `"gpu"` or `"cpu"` under `RequestedMode::Auto`:

| Platform (`platform` field) | Default under `auto` | Subgroup pipeline gate |
|---|---|---|
| `linux_discrete` | `cpu` until measured on hardware; `gpu` when measured within budget | Optional (`subgroups` only when `wgpu::Features::SUBGROUP` is present and allowed; else `baseline`) |
| `windows_discrete` | `cpu` until measured on hardware; `gpu` when measured within budget | Optional |
| `steam_deck` | `cpu` until measured on hardware; `gpu` when measured within budget | Optional |
| `macos_metal` | `cpu` until measured on hardware; `gpu` when measured within budget | Baseline only |
| `ios_metal` | `cpu` until measured on hardware; `gpu` when measured within budget | Baseline only |
| `android_mali` | `cpu` until measured on hardware; `gpu` when measured within budget | Baseline only |
| `android_adreno` | `cpu` until measured on hardware; **never** inherits `android_mali` results | Baseline only |
| `lavapipe` | Always `cpu` under `auto` (`reason: "lavapipe_default_cpu"`); forceable via `mode: "gpu"` | Baseline only |
| `unknown` | `cpu` (`reason: "compute_unavailable"` or `"platform_unmeasured"`) | Baseline only |

A measured platform whose step cost exceeds its frame budget picks `"cpu"` with
`reason: "over_budget"`. Configuration (`GpuPhysicsConfig`) overrides the requested mode
(`"auto"`, `"gpu"`, `"cpu"`), optional body cap, and optional subgroup opt-in.

When `"cpu"` is active, tagged bodies step through `regia_phys_core::World` in `Mode::Fast` under
the same frame lifecycle (`begin_frame`, `step_active_frame`, `end_frame`, `step_frame`). When
`"gpu"` is active, tagged bodies are disabled in the CPU world (`World::disable_body`, awake-set
count = 0, `double_stepped == 0`). Mode switches requested mid-frame take effect at the next
frame boundary after the active path finishes and commits the GPU-to-CPU or CPU-to-GPU pose
handoff while preserving exact IEEE-754 shape, mass, and `(BodyId, generation)` bits.

## Agent methods

Shipped in this milestone:

- `gpu_physics.status`
- `gpu_physics.set_mode`
- `gpu_physics.tag_body`
- `gpu_physics.untag_body`

Batched query and impulse-return methods (`cast_rays`, `shape_cast_batch`, `overlap_batch`,
`take_results`, `take_impulses`) ship in the follow-on coupling and queries lane and are not yet
registered on the dispatcher.

### `gpu_physics.status`

Read-only status query. Never errors on a lockstep world. Returns active `mode`
(`"gpu"`, `"cpu"`, or `"off"`), `reason`, `body_cap`, `solver` (`"xpbd_colored_gs"`),
`platform`, `pipeline` (`"baseline"` or `"subgroups"`), `occupied_slots`, `staging_copies`,
`buffer_creations`, `gpu_dispatches`, `cpu_steps`, `double_stepped`, `lockstep_refused`, and
optional `draw_staging_copies` / `draw_last_instances` when a `PoseInstancedHandle` is attached.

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

### `play.expect` lockstep and zero-readback row

Assert lockstep refusal and zero GPU buffer allocations (or zero pose staging copies in GPU mode)
against the `"GpuPhysics"` resource snapshot:

```json
{
  "jsonrpc": "2.0",
  "id": 5,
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

## Error codes

| Code | RPC | Meaning |
|---|---|---|
| `bad_params` | invalid params | Missing, wrong-typed, or out-of-range parameter, unknown `mode`, or attempting to tag a static body. |
| `body_cap` | invalid params | Tagging would exceed the configured tier-1 body cap. |
| `compute_unavailable` | unsupported | `mode: "gpu"` was forced without a compute-capable GPU device or without `experimental_gpu_physics`. |
| `lockstep_refused` | invalid request | The world is lockstep (`Mode::Strict`, `regia_detsim`, or partner-game authoritative sim). Zero GPU buffers are allocated. |
| `shape_unsupported` | invalid params | Body shape is unsupported on tier-1 GPU physics (only sphere, capsule, and convex hulls with at most 64 vertices are accepted). |
| `unknown_body` | not found | `{ body, generation }` does not match a live (or currently tagged) body in the core physics `World`. |

## Verification

- `cargo test -p regia_phys_gpu`
- `cargo test -p regia_phys_gpu --features experimental_gpu_physics -- --test-threads=1`
- `cargo test -p regia_render --lib pose_instanced`
- `cargo test -p regia_agent --test gpu_phys_render_fallback`
- `cargo test -p regia_agent --features experimental_gpu_physics --test gpu_phys_render_fallback`
