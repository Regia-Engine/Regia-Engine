# Parallel encode

Recording the heavy shadow passes on several threads instead of one (ADR-16074).

## Reading it

`render.parallel_encode` takes no parameters and returns:

| Field | Meaning |
|---|---|
| `profile` | The active profile's switch, or `null` in an app without `RenderSettings`. |
| `parallel_kinds` | How many shadow kinds (sun cascades, spot, point, terrain, overlay) the last frame with shadows recorded on compute-pool tasks. 0 means every kind went on the frame thread. |
| `min_casters` | The caster count below which the frame records serially, because spawning the tasks costs more than it saves. |
| `encode_threads` | Workers that finish command buffers (`FrameRenderer::set_encode_threads`). |
| `last_frame_ms` | The last frame's CPU time: `encode`, `submit`, and `shadow_kinds` (five numbers, the recording time of each shadow kind). |

An app without `RuntimeRenderer` gets the protocol's not-found error.

## Switching it

`render.set_parallel_encode {"on": true}` sets the active profile's switch from the next frame and
returns `before`, `after` and `note`. A value that is not a boolean is an invalid-params error.
`render.set_profile` replaces the profile, which puts the switch back to the preset's value.

With the switch on, each shadow kind that draws is recorded on its own `CommandEncoder` on a
compute-pool task. The frame finishes what it recorded before the shadows, then queues the kinds'
command buffers in kind order, then records the rest. wgpu tracks resource state per command buffer
and places the transitions between buffers of one submit, so the GPU sees the same work in the same
order and the frames are byte-identical to serial recording.

The frame stays serial when:

- fewer than two kinds draw, or the kinds together draw fewer than `min_casters` casters;
- a kind's occlusion culling is active (its second phase reads the first phase's results on the
  frame thread);
- the frame-debugger draw log is open for the frame (an armed pass capture), because it is a
  thread-local of the frame thread;
- bounded command buffers are on (Android), because each segment there is cut at a fixed draw count.

`RenderProfile::parallel_encode` is off in every preset. With GPU-driven instancing each kind
records in about 0.01 ms, and waiting for the pool tasks costs the frame thread more than that
(ADR-16074). Turn it on only for a scene that records many CPU-side shadow draws per kind, and
measure with the bench below first. A host that drives the
renderer itself sets `FrameQuality::parallel_encode`.

## Measuring it

`crates/regia_render/tests/parallel_encode.rs` holds the equality tests (serial against parallel
frames, read back byte by byte, at several encode-thread and compute-pool sizes) and an ignored
bench that prints the per-pass CPU time at 200, 400 and 800 instances with the switch off and on:

```text
cargo test -p regia_render --release --test parallel_encode -- --ignored --nocapture
```

Its numbers belong to the machine and card they ran on. Use a card, not lavapipe, for numbers that
decide anything: lavapipe rasterizes inside `queue.submit`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.parallel_encode
render.set_parallel_encode {"on": false}
```
