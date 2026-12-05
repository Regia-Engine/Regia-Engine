# Public benchmark scenes

`regia bench` runs the public benchmark scene set headless and prints frame stats, so a number can be
reproduced by anyone with the scenes and a card. The set and its licences are in
`docs/benchmark-scenes.md`.

It is a developer tool, like the [replay soak](replay-soak.md): there is no running app to call, so it
has no agent-protocol method. An agent runs the command with `--json` and reads one JSON object.

## Run it

```sh
regia bench --list                                # the set, licences, what is on disk
scripts/fetch-bench-scenes.sh                     # same as regia bench --fetch: the publishable set
regia bench                                       # every publishable scene on disk, 1080p
regia bench synthetic_atrium flight_helmet --frames 600 --size 2560x1440
regia bench --json > bench.json
regia bench --restricted sponza_khronos           # local only: never publish this row
regia bench synthetic_grass_1m template_npc_200 --json   # the generated scenes, with counters
regia bench synthetic_grass_1m template_npc_200 --small --frames 2 --warmup 1 --size 96x54 --json
```

| Flag | Default | Meaning |
|---|---|---|
| `SCENE...` | every publishable scene on disk | Scene ids. Naming one that is not on disk is refused. |
| `--list` | off | Print the set and exit. |
| `--fetch` | off | Download the named scenes, check them and write `LICENSES.txt`, then exit. |
| `--assets DIR` | `.regia/bench-scenes` | Where fetched scenes live. |
| `--restricted` | off | Allow scenes marked local only. |
| `--gltf FILE` | none | Also measure this glTF or GLB, reported as `file:<stem>` and marked not publishable. Alone it measures just that file. |
| `--png-dir DIR` | none | Write each scene's last frame as `<id>.png`, to see what was measured. |
| `--frames N` | 300 | Measured frames per scene. |
| `--warmup N` | 60 | Frames before the measured ones. |
| `--size WxH` | `1920x1080` | Image size. |
| `--held` | off | Hold the camera still instead of one orbit over the measured frames. |
| `--small` | off | Build the generated scenes with counters at their small size: 10,000 grass blades and 20 NPCs. Their rows say `"size": "small"`. For tests on a software rasterizer; never publish a small row as the scene's number. |
| `--json` | off | Print one JSON object on stdout instead of the table. |
| `--on LIST` | none | Turn opt-in renderer features on for their cost: `radiance-cache`, `blue-noise`, `oit`, `sss`, `shadow-occlusion`, `lens-effects`, and the material probes `thin-film` (a film on every non-transmissive material), `transmission` (read the glTF transmission, IOR and volume extensions, which the default load ignores) and `rough-transmission` (that, spread by the material's roughness) (ADR-2309; [Card costs of opt-in renderer features](feature-costs.md)). |
| `--preset NAME` | `desktop-high` | Render tier: `desktop-high`, `desktop-ultra`, `desktop-low` or `deck`. |

Pick the card with the usual variables (`REGIA_GPU_UUID`, `REGIA_GPU_STRICT=1`,
[Performance & benches](../user-guide/perf-benches.md)).

## What it measures

Each scene spawns into an ECS world and renders through `extract_frame` and a persistent
`FrameRenderer` at Desktop High (or `--preset`) into an offscreen target, with two frames in flight. The camera makes
one orbit over the measured frames, starting from the warm-up pose, so culling and shadows do real work
(`--held` measures a still view instead). Skinned models draw in their bind pose.

It does not time a window's present, and the synthetic scenes have no textures. The glTF path loads
images as RGBA8 with no block compression, so its VRAM and sampling cost differ from a cooked game's.

## The report

`--json` prints:

- `schema` (1), `ok`, `engine_version`, `adapter` (`name`, `driver`, `backend`, `device_type`, `gpu_timing`), `size`,
  `warmup`, `frames`, `held`, `preset` and `on` (the features turned on). `adapter.gpu_timing` (ADR-10943) is
  `{ mode, fallback, reason }`: the GPU frame timer's mode (`between_passes`, `pass_boundaries` or `none`) and,
  when it is `none`, the capability fallback code (`fallback_no_timestamps`) and its message. Metal on an Apple
  GPU is `none` (its stage-boundary stamps read 0), so there `gpu_frame_ms` and `bound` are `null`, not 0.
- `scenes`: one object per scene with `id`, `licence`, `publishable`, `meshes`, `materials`, `triangles`,
  `load_s`, `frames`, `fps_p50`, and:
  - `wall_ms`, `cpu_encode_ms`, `cpu_submit_ms`: each `p50`, `p95`, `p99`, `max`, `mean`.
  - `gpu_frame_ms`: the same percentiles, `null` on an adapter without timestamp queries.
  - `bound`: `gpu` when the median GPU frame fills at least 85 % of the median wall frame, else `cpu` (ADR-10792);
    `null` without timestamp queries. On a `cpu` row the card idles between frames (and likely lowers its clocks),
    so the pass times below run long and change between runs: compare passes only on `gpu` rows.
  - `gpu_passes_p50_ms`: median per pass (`shadows`, `clusters`, `gi`, `prepass`, `cull`, `ssao`, `forward`,
    `ssgi`, `ssr`, `post`, `contact_shadows`, `atmosphere`, `clouds`, `fog`, `taau`), then `untimed`: the
    frame's GPU time no named pass covers (translucent, particle and other work between the stamped passes).
    A large `untimed` is work the pass table does not name yet. `taau_entry`, `velocity` and `taau_resolve`
    split `taau` (ADR-10792: the command-buffer cut before the temporal step, the motion-vector pass, the
    upscaler) and are not counted again. An SGSR frame (Desktop Low) has no upscaler draw in that slot:
    its `taau_resolve` is GPU work between two back-to-back stamps (0.35 ms at 1280x800 on RADV), not an
    upscaler cost. Empty without timestamp queries.
  - `draws`: `drawn`, `culled`, `instanced`, `per_object` on the last frame.
  - `last_frame`: `mean_luma` (0 to 255) and `lit_pct`, the percent of pixels over near-black, read back after
    the timing. A frame near zero means the numbers measured nothing: look at it with `--png-dir`.
  - `gpu_memory`: `allocated_bytes` and `reserved_bytes` of the renderer after the last frame (the fields of
    `seeing.memory_report`), `null` on a backend without an allocator report.
  - `probed_materials`, only with a material probe on: `thin_film` and `transmission` (how many distinct
    materials the probes changed) and `rough`. A zero means the feature had nothing to draw on that scene.

### Generated scenes with counters (ADR-2695)

`synthetic_grass_1m` and `template_npc_200` are built from code (no fetched content, fixed seeds and
paths) and add a `counters` object to their row, and `size` (`full` or `small`):

- `synthetic_grass_1m`: an 80 m terrain patch whose grass field is 100 cells x 625 clumps x 16 blades =
  1,000,000 blades, at the ultra grass tier whatever the preset, with the wind on and its clock set from
  the frame index. The camera circles inside the patch at eye height. `counters` has `kind` `grass`,
  `field_blades` (the plan's product), `census` (one frame from above that takes every cell: `patches`,
  `candidates`, and `blades`, the renderer's candidate clumps times the blades per clump, which equals
  `field_blades`), `last_frame` (`drawing`, `quality`, `patches`, `camera_patches`, `candidates`,
  `walked_blades` for the measured view, `max_instances`), `wind` (`strength`, `sway_m`, `clock_s`,
  `frames_prepared`) and `frames`. Blades are counted where the renderer reports them: as clumps it walks.
  The renderer does not report how many clumps survive the density law and the masks (the drawn count).
  The row also has `grass_quality` (`ultra`, the tier the field draws on every preset) and
  `preset_grass_quality` (the tier `--preset` ships: `low` for `deck` and `desktop-low`, `high`,
  `ultra`); when they differ the table prints a line saying so. Read a Deck or Desktop Low grass row
  with that in mind: its grass shadows and blades are the ultra tier's, not that preset's (ADR-10807).
- `template_npc_200`: a plaza with 200 agents walking two opposing flows at mixed speeds, turning round at
  the goal, one fixed 30 Hz step per frame (warm-up included). `counters` has `kind` `npc`, `agents`,
  `skinned_draws` and `skinned_instanced` (the renderer's counters of the last frame), `animation`
  (`steps`, and the totals of `updates`, `skipped`, `poses_evaluated`, `pose_shares`, plus the
  `last_step` with the agents per LOD tier and locked feet) and `path` (`turned_at_goal`, and the
  `nav_digest` and `crowd_digest` of the end state).

Two runs of the same command give the same `counters`: nothing in them reads a clock.

`--list --json` prints `schema` and `scenes` with `id`, `label`, `licence`, `credit`, `publishable`,
`synthetic`, `on_disk` and `bytes`. `--fetch --json` prints `ok`, `assets` and `fetched`.

A published number also names the scene id, the card (exclusive, under its lock), the load average and the
build, and goes into `docs/perf-log.md`. Never compare numbers from a shared card.

## A game's own app, without a window (ADR-10907)

`regia bench` loads glTF scenes. To benchmark a game's own app (its plugins, its HUD) without a window, build
the app with a headless device and drive it yourself:

<!-- ignore-reason: a frame loop inside a game's own benchmark binary: `app`, its plugins and the GPU device come from the game -->
```rust,ignore
let device = RenderDevice::headless()?;
app.insert_resource(device.clone());
// add the game's plugins with a headless renderer; never call App::run
app.finish_plugins();
for frame in 0..(warmup + frames) {
    let t = Instant::now();
    app.update();
    let target = app.world_mut().resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let frame = world.resource::<ExtractedFrame>();
        regia_render::runtime::sync_view_tables(
            &mut runtime.0,
            frame,
            regia_render::runtime::ViewTables {
                overrides: world.get_resource::<regia_render::ExtractedRenderOverrides>(),
                scalar_overlays: world.get_resource::<regia_render::ExtractedScalarOverlays>(),
                shading: world.get_resource::<regia_render::ExtractedMaterialShading>(),
                skinning: world.get_resource::<regia_render::ExtractedSkinning>(),
            },
        );
        let overlay = world.get_resource::<WindowOverlay>();
        runtime.render_window_views_offscreen(&device, frame, (1920, 1080), overlay)
    })?;
    // time it; read back `target.texture` if a check needs the pixels
}
```

`RuntimeRenderer::render_window_views_offscreen` draws every window view the way a window does (viewport
rectangles, the first view clearing what it covers, later views loading) and then the window overlay (runtime
UI, HUD, fade) into the renderer's own `Rgba8UnormSrgb` target, and returns it (`OffscreenTarget`: texture,
view, size). It submits and does not wait or read back, so a loop measures the CPU encode and submit; GPU time
comes from the renderer's GPU timing as in `regia bench`. It is the loop hidden-window screenshots use. There
is no `regia_render` agent method for it: it is a host API.

### In one call (ADR-10923)

`regia_render::offscreen_bench::run_offscreen_bench` runs that loop for you:

<!-- ignore-reason: needs the game's own plugins (`GamePlugins`) and a GPU device -->
```rust,ignore
use regia_render::offscreen_bench::{OffscreenBench, run_offscreen_bench};

let mut app = App::new();
app.insert_resource(RenderDevice::headless()?);
app.add_plugins(DefaultPlugins).add_plugins(GamePlugins); // the game's own setup; never App::run
let report = run_offscreen_bench(
    &mut app,
    &OffscreenBench { width: 1920, height: 1080, warmup: 120, frames: 600, overlay: true },
)?;
println!("frame p50 {:.2} p99 {:.2} ms", report.frame_ms.p50, report.frame_ms.p99);
drop(app);
regia_platform::finish_exit(0, || {}); // the bench runs no exit of its own
```

Each frame is an `App::update`, then the views and (with `overlay`) the `WindowOverlay` drawn offscreen, with at
most two frames in flight: the frame two back is waited for before the next starts, as a window's swapchain
would. `OffscreenBenchReport` holds p50, p95, p99, max and mean, in ms, of the whole frame (`frame_ms`), the update
(`update_ms`), the CPU encode and submit (`render_ms`) and the wait for the GPU (`gpu_wait_ms`: near zero while the
CPU is the bottleneck, most of the frame when the GPU is). Warm-up frames are run and not measured.

The one-call benchmark finalizes pending plugin `finish` and `cleanup` hooks before
inspecting render resources, once across repeated calls. Each draw applies the extracted
skinning, material shading, render overrides and scalar overlays, including in headless
apps without texture-target cameras. Both dimensions must fit the logical device's
`max_texture_dimension_2d` as well as the fixed 16,384 ceiling; otherwise the call returns
`bench_bad_request` before updating the app.


| Error code | Meaning |
|---|---|
| `bench_bad_request` | `frames` is 0, `warmup + frames` is above 1,000,000, or a side is 0, above 16,384, or above the logical device limit |
| `bench_missing_resource` | the app has no `RenderDevice`, `RuntimeRenderer` or `ExtractedFrame` (insert a headless device and add the renderer) |
| `bench_render_failed` | a view failed to render (the frame number and the renderer's text are in the error) |
| `bench_gpu_lost` | the wait for the GPU failed (device lost) |

## Errors

With `--json` an error prints `{"ok": false, "code", "message"}`. The exit is 2 for a refused request and 1
for a failed run.

| Code | Exit | Meaning |
|---|---|---|
| `bench_unknown_scene` | 2 | No scene with that id. |
| `bench_scene_missing` | 2 | The scene is not on disk: run `--fetch`. |
| `bench_scene_restricted` | 2 | The scene is local only: pass `--restricted`. |
| `bench_unknown_feature` | 2 | An `--on` name that is not a feature. |
| `bench_bad_args` | 2 | `--frames` is zero, or `--preset` names no tier. |
| `bench_manifest_invalid` | 1 | The embedded manifest does not validate (a bug in this build). |
| `bench_fetch_failed` | 1 | A download or a write failed. |
| `bench_checksum_mismatch` | 1 | A download does not match its pinned size and SHA-256. It was removed. |
| `bench_load_failed` | 1 | The scene does not parse or draws nothing. |
| `bench_render_failed` | 1 | A frame failed. |
| `bench_no_gpu` | 1 | No device, or `REGIA_GPU_STRICT=1` and the requested card was not found. |
