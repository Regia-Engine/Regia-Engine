# Physics backend

`regia_physics` steps its world through one of two backends, chosen when the crate is compiled
(ADR-14796). The default build uses the rapier pipeline. Building with the `phys_v2` cargo feature
steps the same facade with the engine's own solver (`regia_phys_core`). The facade API, the ECS
components and the agent methods are the same on both builds.

Alpha status: the new solver behind the phys_v2 feature, with the stability, tunneling and
determinism bars met on the single-threaded path and its measured speed recorded. The throughput
targets (20k boxes, 2,000 boxes in 2 ms) are NOT alpha bars; they land with S4 later in v0.9.

Today the facade path on `phys_v2` meets the determinism bar; the 20-box stack-rest, 500 m/s bullet and thrown-body
cave checks are still open, so treat `phys_v2` as a preview and keep rapier for shipping builds.

## Building with phys_v2

```text
cargo run -p <game> --features regia_physics/phys_v2
```

The rapier crate is still linked under `phys_v2`. It keeps the body, collider and joint sets and
answers scene queries (ray casts, shape casts, overlaps). Only stepping moves to the new solver.
A build with `phys_v2` and without rapier is not supported in alpha.

## Reading the backend

`physics.backend` takes no params and writes nothing. It returns:

| Key | Meaning |
|---|---|
| `present` | `true` when the world has a `PhysicsWorld` resource. When it is `false` the other keys describe the compiled default. |
| `name` | `"rapier"` or `"phys_v2"`. |
| `mode` | The determinism mode: `"Strict"` or `"Fast"` on `phys_v2` (the facade steps single-threaded), `"rapier"` on the default build. |
| `core_version` | The `regia_physics` crate version. |
| `unsupported` | Feature names the backend does not implement. Empty on rapier. |
| `unsupported_hits` | Object from a feature name to how many times the running world asked for it. |

A facade call that `phys_v2` does not implement never panics and never silently does nothing. Calls
that return a value return the "not supported by this backend" error; the per-step features in
`unsupported` (for example locked axes or facade vehicles on `phys_v2`) are skipped and counted in
`unsupported_hits`, so an agent can see that a scene relies on one.

This call needs the `read` permission.

## Save and restore

On `phys_v2`, `PhysicsWorld::save_backend_state` and `restore_backend_state` capture and restore the
solver state, and `backend_state_hash` returns its state hash. On rapier they return the
"not supported by this backend" error and `None`. The same scene stepped the same number of times
gives the same hash, and a run that saves, steps on, restores and steps again gives the same hash
as a straight run.

## Known issues

- Positions are `f32` (the `Pos` alias). Precision degrades past about 16 km from the origin.
- A joint whose structure changes (bodies, axes, frames, limits) is rebuilt, which drops its warm start for one step; a motor tune keeps the joint and its warm start (ADR-15067).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
physics.backend
```
