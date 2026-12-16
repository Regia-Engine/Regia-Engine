# Held frames with animated skins

`render.stats` includes `screen`, the runtime renderer's last main-view screen-pass report.
A fixed camera and root transform may reuse screen-space lighting only while each draw's
joint palette content also holds. Moving a joint invalidates AO, SSGI, SSR and the frozen
temporal resolve. Copying the same matrix bits into another allocation preserves reuse.

| Field in `screen` | Meaning |
|---|---|
| `frame` | The renderer's `frame_index()` counter, sampled with the last screen-pass report. |
| `skin_content_key` | Sixteen lowercase hexadecimal digits identifying palettes in draw order, associated with object keys. Zero without any submitted skin palette. Diagnostic only, not an asset id or a persistence contract. |
| `held_frames` | Consecutive matching complete screen keys with a cached view available; zero on invalidation. |
| `gather_reuse` | Half-resolution SSGI reused its previous gather; false when a frozen resolve bypasses compositing. |
| `resolve_frozen` | The converged temporal resolve served its previous output. |
| `screen_cache_hit` | The cached screen composite was served without a frozen temporal resolve. |
| `ssao`, `ssgi_gather`, `ssgi_composite`, `ssr`, `sssr` | Whether each pass was recorded on this frame; `ssr` is the linear march, `sssr` the stochastic path. These are booleans, not cumulative counts. |

The palette identity includes the uploaded prefix length (at most 256 joints), matrix float
bits and joint order. Empty palettes are rigid. Folded one-joint skins and compute-skinned
draws retain their submitted palette in this identity. Each palette participates beside its
own draw in the screen key, so swapping palettes between objects invalidates reuse. Morph
weights still participate through their existing content key. A palette change resets the
held count even if the changed joint does not alter the projected silhouette.

`RenderStats` is a predicate snapshot of `render.stats`, available to `play.wait_until` and
`play.expect`. No new method or error code is introduced. Without a runtime renderer,
`render.stats` keeps its existing not-found error; direct `FrameRenderer` hosts can read
`screen_pass_report()`, `screen_reuse_report()` and `frame_index()`. The new
`ScreenReuseReport` keeps content identity and reuse decisions separate from dispatch flags;
`ScreenPassReport::default()` still means no screen pass was recorded.

For a deterministic check, hold the camera and object transforms, select single-sample HDR
with a depth prepass and static-screen reuse (`screen_space_gi` and `paged_sun_shadows`),
and use the original TAAU resolve. Hold one pose for 40 rendered frames (the resolve's
convergence window is 32). Disable unrelated changing lights, weather and probe updates.
Capture `render.stats`, advance the clip by one fixed step, and wait for a newer rendered
frame counter:

```json
{"method":"play.wait_until","params":{"condition":{"resource":"RenderStats","path":"screen.frame","op":"gt","value":40}}}
{"method":"play.expect","params":{"assertions":[
  {"name":"pose invalidates hold","condition":{"resource":"RenderStats","path":"screen.held_frames","op":"eq","value":0}},
  {"name":"resolve advances","condition":{"resource":"RenderStats","path":"screen.resolve_frozen","op":"eq","value":false}},
  {"name":"AO refreshes","condition":{"resource":"RenderStats","path":"screen.ssao","op":"eq","value":true}}
]}}
```

Replace `40` with the observed counter. Also check `ssgi_gather` and whichever reflection
pass the quality enables. Compare `skin_content_key` before and after, and capture the
posed region with `play.frame` (a direct-render host supplies the actual readback through
`FrameFeed`). Rehold the new pose, replace its palette allocation with identical content,
and expect the same identity and held reuse. Other screen-key changes can independently
cause a miss; the palette identity alone does not promise a hit. TSR and FSR 3 intentionally
opt out of static-screen reuse, and quality modes without the reuse gate keep rendering.

Automated acceptance: `cargo test -p regia_render --test held_skin_cache` checks matrix edits,
allocation independence, reassignment, ordering, empty palettes, rigid folding, morphs and
reuse-off behavior, half-resolution SSGI gather reuse and compute skinning without goldens. `cargo test -p regia_agent --test held_skin_cache` samples
an in-place two-joint clip, waits on the renderer counter, asserts pass decisions and captures
the advancing pose through the real dispatcher.

For comparison artifacts, set `REGIA_HELD_SKIN_CAPTURE_DIR` to a directory outside the
checkout when running either acceptance test. It writes PNGs for the held pose and fixed
steps atomically. Without that variable the tests write no captures. These files are not
registered golden images and do not replace the pixel and pass-decision assertions.

For remote agent runs, `REGIA_HELD_SKIN_CAPTURE_LOG=1` emits named JSON records containing
the `play.frame` PNG replies to test output. Collect and decode those records into the
comparison-artifact directory outside the checkout.
