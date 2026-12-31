# 146 — GPU physics, tier 1 (non-authoritative)

Status: design, pre-alpha (v0.9.6). ADR-15690. This page is the contract for the
`regia_phys_gpu` crate.

Tier 1 is debris, props, loose bodies, and batched queries whose answers are not on a
lockstep path. Tier 2 (joints on the GPU, two-way coupling, fracture, cloth and soft
bodies) is out of scope here and waits until after the alpha.

## 1. Ground rules

1. **Lockstep never runs on the GPU.** `Mode::Strict` worlds, `regia_detsim` worlds, and any
   world a partner game steps as its authoritative sim stay on the CPU. GPU floating point
   is not bit-identical across vendors, drivers, or shader compilers, so it cannot enter a
   state hash or a replay. Enabling GPU bodies on such a world returns
   `GpuPhysicsError::LockstepRefused`. The agent code is `lockstep_refused` (§ 8).
2. **The GPU result is non-authoritative.** Poses, contacts, and impulses from this crate
   are presentation and gameplay effects. They are not mixed into `StateHash` or `DetState`.
3. **wgpu baseline limits only.** Shaders use f32 and u32. They do not require 64-bit
   integers, 64-bit atomics, or subgroups. A subgroup permutation may exist as a second
   pipeline, selected only when the device advertises the feature, and it must compute the
   same pairs and the same contact count as the baseline pipeline on a fixed scene.
   Workgroup memory and storage-buffer counts stay inside the WebGPU required limits
   (`maxStorageBuffersPerShaderStage` 8, `maxComputeWorkgroupStorageSize` 16384,
   `maxComputeInvocationsPerWorkgroup` 256). 32-bit storage atomics (`atomicAdd` on
   `atomic<u32>`) are allowed. They are in the WebGPU core language.
4. **The same bodies have a CPU path.** When compute is missing, over the body cap for
   the device, or slower than the platform bar, those bodies step through `regia_phys_core`
   in `Mode::Fast`. The picker is per platform and the agent can read it (§ 7, § 8).
5. **No second solver crate.** The GPU layout is a mirror of bodies that already live in
   a `regia_phys_core` store. The core store remains the identity of a body (id, generation,
   shape, mass, sleep thresholds). The GPU holds a dense SoA copy for the bodies tagged
   into the fast tier.

## 2. Solver

Four public methods were compared. The tier-1 solver is **XPBD**, iterated with
**graph-colored Gauss-Seidel**. Jacobi is the residual and the low-end schedule of that
same update, not a second model. AVBD is recorded for tier 2 and is not the tier-1 solver.

| Method | Stack stability | Convergence per ms | Mobile baseline (no 64-bit atomics, subgroups optional) |
|---|---|---|---|
| AVBD (Giles, Diaz, Yuksel, SIGGRAPH 2025) | The paper's GPU run holds large rigid stacks at a low iteration count (their figure: 110 000 blocks, 4 iterations). | Few heavy iterations. Each unknown is a vertex block (a small dense solve of every constraint on that vertex). | The block solve is register-heavy and divergent. Subgroups would accelerate it and must not be required. A rigid body is a 6-DoF inertia, not a particle vertex, so the published block does not match our store without a larger constraint graph. |
| XPBD (Macklin, Müller, Chentanez, 2016) | Hard contacts (compliance 0) plus the 2019 substep result settle a stack without the iteration count changing the stiffness. | Each iteration is a few f32 operations per contact, so many iterations fit in a millisecond. | Scalar f32 update. No 64-bit atomics. No subgroups. Maps onto one node per rigid body. |
| Graph-colored Gauss-Seidel (Fratarcangeli, Tibaldo, Pellacini, 2016; coloring rounds after Luby, 1986) | One iteration carries an impulse along the stack, one color at a time, which is the serial Gauss-Seidel order across colors. | Better per iteration than Jacobi. The extra cost is the coloring, which a debris contact graph repeats only when the pair list changes. | Independent-set rounds use 32-bit atomics and f32 priorities. No subgroups. |
| Jacobi | An impulse moves one body per iteration. A ten-high stack needs at least ten iterations to feel the ground, and more to settle. | The kernel is the cheapest and the convergence is the worst, so the millisecond buys less stack. | Fully parallel. Two buffers, no atomics on the body state. |

**Decision.** XPBD is the constraint model. The parallel schedule is graph-colored
Gauss-Seidel. Reasons, in the order the design was scored:

- **Stack stability.** Debris piles and prop stacks are the tier-1 scene. Colored
  Gauss-Seidel propagates a contact through the pile in one iteration. Jacobi does not.
  AVBD's published stacks are strong, and they are not the tier-1 pick because of the
  next two rows.
- **Convergence per millisecond.** An XPBD contact iteration is small enough that a 5080
  budget (§ 9) can spend several iterations inside a 16.6 ms frame after broadphase and
  narrowphase. AVBD spends the millisecond on a dense block. That block is the right tool
  for a soft-body vertex (tier 2), not for a rigid debris body whose unknowns are already
  a 6-vector in `regia_phys_core`.
- **Mobile limits.** Mali and Adreno must run the baseline shader. XPBD plus coloring
  stays inside that shader. A platform cap `max_gs_colors` (32 on a discrete GPU, 8 on
  Mali and Adreno) bounds the number of serial dispatches. If a frame would need more
  colors, that frame runs the same XPBD formula as Jacobi: each contact writes a private
  delta and a following kernel averages the deltas on the body. The formula does not
  change.

The XPBD update, in operation order, for one contact scalar λ (Macklin et al. 2016):

1. `α̃ = α / (Δt * Δt)` (compliance α; a hard contact uses `α = 0`).
2. `w = ∇C · (M⁻¹ ∇C)` (the generalized inverse mass along the constraint gradient).
3. `Δλ = (−C − α̃ * λ) / (w + α̃)`.
4. For a unilateral contact, if `λ + Δλ` would become negative, set `Δλ = −λ` so λ stays
   at 0 (no sticky contact).
5. `λ = λ + Δλ`, then `Δv = M⁻¹ ∇C * Δλ` added to the two bodies.

`M⁻¹` is the body's inverse mass and its inverse inertia. Tier 1 stores a diagonal inverse
inertia in the body frame (`inv_ixx`, `inv_iyy`, `inv_izz`) because sphere, capsule, box,
and the convex hulls we accept have that shape or a diagonal approximation written down
by the narrowphase lane. Off-diagonal inertia is out of scope for tier 1.

Substeps (Macklin, Müller, Chentanez, Kim, 2019) are a picker field, not a different
solver: 2 on a discrete GPU, 1 on Mali and Adreno. The substep divides `Δt` and repeats
integrate → broadphase → narrowphase → colored solve. Sleep runs once, after the last
substep.

Gauss-Seidel across colors means color `k` reads the velocities written by color `k-1`.
Within a color, no two contacts share a body, so the writes do not race. Coloring is Luby
independent-set rounds on the contact graph: a contact's priority is a hash of its pair
key (f32 or u32, no 64-bit atomic), a contact joins the current color when its priority
beats both endpoints' other candidates, and the round repeats until every contact is
colored or `max_gs_colors` is hit. The residual uses the Jacobi schedule above.

## 3. Data layout

The core `World` stays the owner of `Body` (id, generation, `BodyType`, transform, mass,
inverse mass, inverse inertia, velocities, sleep threshold, sleep time, shape). A body
enters the GPU tier only from `Mode::Fast`, and only when its shape is one of:

| Shape | GPU record |
|---|---|
| Sphere | radius |
| Capsule | radius, half-height along body Y |
| Box | three half-extents |
| Convex hull | at most 64 vertices, stored in a vertex heap; the record is `(first, count)` |

Triangle meshes and heightfields are static. They are not GPU bodies. The core static BVH
(or the static triangle set, when that is the world's static store) is uploaded as a node
buffer when the static world changes, not every frame. A GPU body collides with that
buffer in the narrowphase. Rebuilding the static tree on the GPU is out of scope.

Dynamic and kinematic GPU bodies are a dense SoA, indexed by a `gpu_slot: u32`. A side
table maps `(BodyId, generation)` to a slot and back. Slot `u32::MAX` means the body is
not on the GPU. The SoA is 16-byte aligned. Element `i` is slot `i`.

| Buffer | Stride | Contents |
|---|---|---|
| `position` | 16 | `vec3` world position of the center of mass, `w` unused |
| `orientation` | 16 | unit quaternion, body to world, `(x, y, z, w)` |
| `linear_velocity` | 16 | `vec3` m/s, `w` unused |
| `angular_velocity` | 16 | `vec3` rad/s, body frame, `w` unused |
| `inv_mass_inertia` | 16 | `inv_mass`, `inv_ixx`, `inv_iyy`, `inv_izz` |
| `flags` | 16 | `u32` type (dynamic 0, kinematic 1), shape kind, sleep state, color hint; the rest padding |
| `shape` | 16 | shape parameters or `(first, count)` into the convex heap |
| `aabb` | 32 | world AABB, two `vec4` (`min.xyz`, `max.xyz`) |

The convex heap is a separate `vec4` vertex buffer (xyz, `w` unused), capped so the
binding stays under the device's `max_storage_buffer_binding_size`. A world that would
exceed the cap is refused with `body_cap` before any upload (§ 8).

Sleep state, λ, and the contact list live in GPU buffers that are not read into the core
snapshot. The core `sleep_threshold` and `enable_sleep` are copied into `flags` and a
small `sleep` buffer (`threshold`, `time`) when the body is tagged.

## 4. Pipeline

One frame of a GPU tier, in order. Each stage is its own compute pass so a timestamp
query can time it. Passes in one encoder stay ordered.

1. **Integrate.** Dynamic bodies only. Operation order matches the core Fast step's
   velocity integration then position integration (`integrate_velocities`, then
   `integrate_positions`): gravity and the accumulated force scaled by inverse mass are
   added to linear velocity, torque to angular velocity, then linear and angular damping,
   then the speed clamps, then the position advances by the new linear velocity times
   `Δt`, then the quaternion advances by the new angular velocity times `Δt`. Kinematic
   bodies skip this stage. The implementation lane writes the exact multiply order in the
   rustdoc of the integrate shader and checks an isolated body against the core Fast step
   for one tick with no contacts (same bits are not required across GPUs; the test is
   "the CPU oracle and this GPU agree on this device").
2. **AABB and LBVH broadphase.** World AABBs from the integrated pose. Morton codes
   (30 bits, 10 per axis) over the scene domain, radix sort by the existing
   `regia_vfx::gpu::radix_sort::GpuRadixSort` (30 key bits, payload = slot), then the
   Karras 2012 binary radix tree, then a bottom-up AABB refit of one tree level
   per compute dispatch. A node writes its united child box, then stores a
   32-bit ready flag. A parent reads a child's box only on a later dispatch,
   after the pass barrier. A same-dispatch atomic does not publish that box
   across workgroups: on a discrete GPU that race dropped overlapping pairs
   while the pair-overflow and stack flags stayed clear. The pair counter is
   the 32-bit `atomicAdd`. If the root flag is still unset after the level
   budget, the stage sets a refit-incomplete flag and the pair list is not
   used. The pair list is `(slot_a, slot_b)` with `slot_a < slot_b`. The spike
   (§ 10) is this stage alone.
3. **Batched narrowphase.** One thread per broadphase pair. Sphere, capsule, box, and
   convex (64 vertices) against each other and against the static BVH. The output is a
   contact manifold of at most four points: normal (from A to B), penetration, and the
   point. A pair that does not collide writes nothing.
4. **Contact solve.** Color the contact graph (§ 2), then XPBD colored Gauss-Seidel, for
   each substep. Static-tree contacts treat the static side as infinite mass.
5. **Sleep.** After the last substep, a dynamic body whose linear and angular speed have
   stayed under its `sleep_threshold` for its accumulated `sleep_time` is marked asleep
   and skipped by integrate and solve. A contact with an awake body, or a kinematic body
   whose pose changed, clears `sleep_time`. This mirrors the core rule that a sleeping
   body wakes when an awake body touches it. Sleep is not hashed.

Force and torque buffers are cleared at the end of the solve. The game fills them before
the next integrate, on the CPU, into a buffer that is uploaded with the kinematic poses.

## 5. Coupling to CPU bodies

CPU sim bodies (vehicles, characters, anything the core is stepping) enter the GPU world
as **kinematic obstacles**:

- After the CPU step, their poses and world AABBs are uploaded into free GPU slots with
  `flags.type = kinematic` and inverse mass 0.
- They are not integrated.
- A contact between a GPU dynamic body and a kinematic obstacle applies the XPBD impulse
  to the dynamic body only.
- An overlap that existed before the frame gives the dynamic body a bounded separation speed.
  The position solve removes the depth in one substep and the velocity projection would then leave
  the body at rest inside the path of the obstacle. Instead the projection stops at
  `clamp((overlap - 0.02 m) * 10 /s, 0, 0.5 m/s)`, where `overlap` is the depth minus what the
  dynamic body moved in the substep and what the obstacle moved in the frame. Landing on, resting
  on and being carried by an obstacle therefore add no speed (ADR-17328).
- The equal-and-opposite impulse is appended to an impulse buffer
  `{ cpu_body, impulse, point, frame }`.

That buffer is read back **one frame later**. It is not applied inside the lockstep step.
A game that wants the shove calls `apply_gpu_impulses` on a `Mode::Fast` world, which adds
the impulses to the named core bodies on the next CPU step. On `Mode::Strict`, on a
`regia_detsim` world, and on a partner-game sim world, `apply_gpu_impulses` returns
`LockstepRefused` and writes nothing.

The impulses are dropped if the CPU body was destroyed (generation mismatch). They are
never written into a snapshot.

## 6. Batched queries

Queries run on the GPU BVH from the latest completed frame. The results are available on
the **next** frame, not the frame that submitted them.

| Query | Input | Output |
|---|---|---|
| Ray batch | origin, direction, max distance, mask | closest hit: slot or static id, fraction, normal |
| Shape-cast batch | shape record, transform, displacement | closest hit fraction |
| Overlap batch | AABB or sphere | slot list, capped |

A shape cast sweeps the core of the shape (a point for a sphere, a segment for a capsule) and
treats the radius as a margin of the GJK ray cast, for the cast shape and for the hit body alike.
The loop ends on tolerances relative to the size of its operands, because an absolute one lies
below `f32` rounding for shapes a few meters from the origin of the cast.

A result token names the batch. Reading it on the same frame returns `results_not_ready`.
Reading an unknown token returns `unknown_token`. Query hits are not lockstep input. A
game that needs a hashed ray uses the core query on the CPU.

## 7. Render and fallback

**Render.** Debris and props that are on the GPU draw by instancing from the GPU
`position` and `orientation` buffers. The vertex shader reads those storage buffers at the
instance index. There is no pose readback on the draw path.

**Fallback.** The picker (§ 7.1) chooses `gpu` or `cpu` per device. On `cpu`, the same
body ids are awake in the core `Mode::Fast` world and the instance buffer is filled from
`Body::transform` on the CPU. On `gpu`, those bodies are not in the core awake set, so
they are not stepped twice. Switching mode takes effect on the next frame: GPU → CPU
copies the latest poses back into the core bodies before the CPU step (one frame late
relative to the last GPU integrate); CPU → GPU uploads the core poses and clears GPU
sleep and λ.

### 7.1 Picker

Evaluated once at device creation and again if the device is lost. The agent can force a
mode; a forced `gpu` on a lockstep world still returns `lockstep_refused`.

| Platform | Default | CPU when |
|---|---|---|
| Linux, discrete Vulkan | `gpu` | the adapter has no compute shader, or the storage-buffer limit cannot hold the body cap |
| Windows, discrete Vulkan or DX12 | `gpu` | same |
| lavapipe / software Vulkan | `cpu` | always, unless the process is the spike bench or a test that sets the force flag |
| Steam Deck | `gpu` if the bar in § 9 holds for the chosen cap, else `cpu` | measured by the platforms lane |
| macOS Metal | `gpu` if the baseline limits fit | no compute, or the limit probe fails |
| iOS Metal | `gpu` if the baseline limits fit | same; games only |
| Android Mali | `gpu` if the baseline limits fit and the § 9 cap holds | Adreno and Mali are separate rows; a fail on one does not change the other |
| Android Adreno | same, its own cap | same |

The probe reads wgpu limits and features. It does not require subgroups or 64-bit atomics.
Missing subgroups selects the baseline pipeline and is not a failure.

## 8. Agent protocol

Methods are synchronous in the protocol and the GPU work is one frame behind, as § 5 and
§ 6 say. Error codes are lowercase ASCII, digits, and underscores. The book page
`book/agents/gpu-physics.md` is written by the platforms lane from this section; the
methods do not exist until that change and the coupling lane land, so this design change does
not add a `book/COVERAGE.md` row.

| Method | Arguments | Success | Errors |
|---|---|---|---|
| `gpu_physics.status` | none | `{ "mode": "gpu" \| "cpu" \| "off", "reason": "<text>", "body_cap": <u32>, "solver": "xpbd_colored_gs" }` | none on a Fast world |
| `gpu_physics.set_mode` | `{ "mode": "auto" \| "gpu" \| "cpu" }` | the status object | `lockstep_refused`, `bad_params`, `compute_unavailable` (forced `gpu` with no compute) |
| `gpu_physics.tag_body` | `{ "body": <id>, "generation": <u32> }` | `{ "slot": <u32> }` | `lockstep_refused`, `bad_params`, `shape_unsupported`, `body_cap`, `unknown_body` |
| `gpu_physics.untag_body` | `{ "body": <id>, "generation": <u32> }` | `{ "ok": true }` | `lockstep_refused`, `unknown_body` |
| `gpu_physics.cast_rays` | `{ "rays": [ { "origin": [3], "direction": [3], "max_distance": <f32> } ] }` | `{ "token": "<id>" }` | `lockstep_refused`, `bad_params`, `body_cap` |
| `gpu_physics.shape_cast_batch` | batch of shape, transform, displacement | `{ "token": "<id>" }` | same |
| `gpu_physics.overlap_batch` | batch of AABBs or spheres | `{ "token": "<id>" }` | same |
| `gpu_physics.take_results` | `{ "token": "<id>" }` | `{ "ready": true, "hits": [ ... ] }` | `results_not_ready`, `unknown_token`, `lockstep_refused` |
| `gpu_physics.take_impulses` | none | `{ "frame": <u64>, "impulses": [ { "body", "generation", "impulse": [3], "point": [3] } ] }` | `lockstep_refused` |

`expect` row, required: on a `Mode::Strict` world, on a `regia_detsim` world, and on a
world flagged as a partner-game sim, every method except a status read that returns
`mode: "off"` fails with `lockstep_refused` and does not allocate a GPU buffer.

`gpu_physics.status` on a lockstep world returns `{ "mode": "off", "reason": "lockstep_refused" }`
and is not an error, so a probe can read the refusal without a failed call. Any method
that would tag, query, or take impulses on that world is `lockstep_refused`.

Rust error, in the future `regia_phys_gpu` crate:

```rust
pub enum GpuPhysicsError {
    LockstepRefused,
    ComputeUnavailable,
    ResultsNotReady,
    UnknownToken,
    BodyCap,
    BadParams,
    ShapeUnsupported,
    UnknownBody,
}
```

`GpuPhysicsError::code` returns the snake-case string in the table. No other code is
introduced for tier 1.

## 9. Speed bars

These are acceptance bars for the implementation lanes, not a comparison claim against
another engine. A published paper's timing is that paper's measurement on that paper's
machine.

| Host | Bar | What is counted |
|---|---|---|
| RTX 5080 (the test machine, Gen5 x8) | 100 000 dynamic debris bodies, one tier-1 frame ≤ 16.6 ms (60 Hz), including integrate, LBVH, narrowphase, XPBD colored Gauss-Seidel, and sleep | spheres and boxes, the scene density of the spike (about eight overlaps per body), 2 substeps, no readback on the draw path |
| Steam Deck | 8 000 dynamic debris bodies ≤ 16.6 ms | same scene family; the platforms lane publishes the measured maximum as well |
| Android Mali (test phone) | 2 000 dynamic debris bodies ≤ 33.3 ms (30 Hz) | 1 substep, `max_gs_colors` 8 |
| Android Adreno | same bar as Mali, measured separately | do not copy the Mali number across |
| lavapipe | not a shipping target | the spike bench runs here; the picker defaults to CPU |

The broadphase spike (§ 10) reports only the LBVH stage. It does not by itself meet the
100 000-body frame bar. The narrow-solve lane's bench is what closes that bar.

If tier 1 misses these bars at the v0.9.6 integration cut, it ships behind
`experimental_gpu_physics`, off by default, or it moves to a later version. It does not
block the alpha. The feature is off unless the picker selects `gpu` and the feature is on.

## 10. Broadphase spike (removed)

The LBVH broadphase started as a bench-only spike crate, `regia_phys_gpu_spike`. The broadphase
in `crates/regia_phys_gpu/src/broadphase/` replaced it, with the CPU oracle in
`crates/regia_phys_gpu/src/broadphase/oracle.rs`, and the spike crate is no longer in the workspace.
`cargo run -p regia_phys_gpu --features experimental_gpu_physics --bin phys_gpu_broadphase_bench`
runs the broadphase bench.

## 11. Provenance

Papers and the reuse of the existing radix sort are logged in `docs/provenance.md`.
The spike's tree build is original code written from Karras 2012. No PhysX source was
read. NVIDIA publishes that SDK under the BSD 3-clause licence; a later change that wants
a side-by-side count reads the licence file before any of that source and follows the
permissive-port rules if it copies anything.
