# Taking a warming renderer back early (agents)

`PipelineWarmQueue::warm_renderer` moves a game's renderer to a warm worker. When the player enters the scene before
the warm is complete, the host needs that renderer back without showing a half-drawn frame and without compiling on
the frame thread. `RendererWarm::request_handoff(&queue)` asks for it (ADR-17546). It never blocks.

Work is finished whole on the queue or dropped whole:

| The job when asked | What happens | `WarmHandoff` |
|---|---|---|
| Queued, not started | It leaves the queue. The renderer is back at once, untouched. | `Unwarmed` |
| Running a frame warm (`warm_scene`, `warm_extracted*`) | The worker finishes the frame it was given, and the window-size frame when the warm has a window. Variants for later play that it has not started are dropped and build on first use. | `FrameReady` |
| Running a custom closure | The closure ends at its next `warm_cancelled()` check outside a rendered frame. | `Partial`, or `FrameReady` after a frame warm |
| Finished | Nothing changes. | `Complete` |
| Failed, panicked, or the queue shut down meanwhile | A renderer that may be mid-frame is not returned. The stand-in stays. | `Failed` |

`WarmHandoff::is_frame_warm()` is true for `Complete` and `FrameReady`: drawing the warmed scene builds no pipeline.
After `Unwarmed` or `Partial`, warm the renderer again before drawing with it, or its first frames compile.

## Host code

```rust
use regia_render::{FrameRenderer, PipelineWarmQueue, RendererWarm};

/// The player enters the scene: ask once.
fn enter(warm: &RendererWarm, queue: &PipelineWarmQueue) {
    warm.request_handoff(queue);
}

/// Once per frame. Until it returns true, present the loading screen or the last picture.
fn scene_can_draw(warm: &RendererWarm, runtime: &mut FrameRenderer) -> bool {
    warm.take_into(runtime)
        .is_some_and(|back| back.installed && back.state.is_frame_warm())
}
```

`take_into` puts the renderer in the stand-in's place, moves over what was installed on the stand-in (effect layers,
terrain, lighting) and frees the stand-in on another thread. With `take` the host does that itself.

The wait is the time of the compiles the scene needs. On a cold driver that can be seconds, spent on the worker while
the window keeps presenting. `RendererWarm::handoff()` reports the state without taking the renderer.

## Agent protocol

`render.pipeline_warm` reports `handoffs`, the renderers asked back from this queue so far. Each one counts in
`requested` and in the state it is in now:

```json
{"id":1,"method":"render.pipeline_warm","params":{}}
```

```json
{"handoffs":{"requested":1,"warming":0,"complete":0,"frame_ready":1,"partial":0,"unwarmed":0,"failed":0}, "...": "..."}
```

To check a first visit: read `handoffs` until `warming` is 0, expect `failed`, `partial` and `unwarmed` to be 0, then
visit the scene and expect `pipelines_outside` not to grow. A handed-off job does not count in its tier's
`jobs_failed`; a job removed from the queue does, as a canceled one.

## Errors

None new: `render.pipeline_warm` adds a field only.

## Tests

`cargo test -p regia_render --lib pipeline_warm::handoff` asks for the renderer at chosen pipelines of a cold warm and
compares every presented frame, and the pipelines each visit frame compiles, with a warm nobody interrupted.
