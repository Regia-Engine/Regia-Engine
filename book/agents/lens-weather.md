# Lens weather: rain and grit on the lens (agents)

The lens weather pass puts water and dust on the glass in front of one camera: a cockpit canopy,
a helmet visor or a vehicle camera in the rain (ADR-16458). It runs on the scene-referred HDR image at
the frame's `before_post` slot (the frame graph lists it as the registered pass `lens_weather`, see
[Frame graph and host passes](render-graph.md)), before exposure, bloom and the tonemap, so a
droplet catching a lamp blooms like the lamp does.

- **Rain.** Droplets sit on a jittered lattice of about seven cells per viewport height, rotated so
  one axis runs along the wipe direction. Each droplet is a small lens: it shows the frame behind
  it inverted and minified, read from a point mirrored through the droplet's centre, with a darker
  rim where the glass curves away. `rain` (0–1) sets how many cells hold a droplet and how big they
  are. Droplets fade in, run and fade out on a 2.5 s cycle each, so the pattern renews.
- **Wipe.** `wipe_dir` is the direction droplets run in viewport space, x right and y up, so
  `[0, -1]` runs them down the glass (rain on a windscreen) and `[1, 0]` runs them to the right
  (airflow over a canopy). Its length scales the speed: length 1 moves one lattice cell
  (one-seventh of the viewport height) per second; the length is at most 4. `[0, 0]` beads the
  droplets in place.
- **Grit.** Fixed dark specks on a finer lattice (48 cells per viewport height) and a slight veil
  toward a blurred copy of the frame. `grit` (0–1) sets how many specks show, how dark they are
  and how strong the veil is. Grit does not move.

With rain only, the pass writes back the exact pixel it read outside a droplet, so the rest of the
frame is unchanged. Grit's veil touches every pixel of the view a little.

## Opt-in

`PostSettings::lens_weather` is `None` by default, and a view with no weather, or with `rain` and
`grit` both 0, records nothing: the frame is byte-identical to one without the pass. The weather of
a view comes from, in order:

1. the project's `PostSettings::lens_weather` (`RenderSettings`),
2. a `LensWeather` component on the camera, which replaces the project's for that camera.

The pass is not gated by the quality preset: it runs on every preset and platform once asked for.
The `LensWeather` component is a runtime component and is not saved with the scene; set it from
game code or with `render.set_lens_weather`.

```rust,wrap
use regia_render::LensWeather;
# let mut post = regia_render::PostSettings::default();

post.lens_weather = Some(LensWeather { rain: 0.6, grit: 0.0, wipe_dir: [0.0, -1.0] });
```

## Methods

| Method | Permission | What it does |
|---|---|---|
| `render.lens_weather { entity? }` | read | A camera's lens weather, what its view resolves to, the wipe it runs at, the pass's row and counters. |
| `render.set_lens_weather { entity?, rain?, grit?, wipe_dir?, remove? }` | edit scene | Sets a camera's `LensWeather` (inserting it), or removes it. |

`entity` defaults to the active window camera (the window camera with the lowest `order`).

### `render.lens_weather`

Params: `entity` (default the active window camera).

Result:

- `entity`: the camera.
- `has_component`, `component`: the camera's `LensWeather` (`null` when it has none).
- `project`: the project's `PostSettings::lens_weather` (`null` when `None`).
- `effective`: what the view draws with, the component when there is one, else the project's,
  with values clamped to their ranges (`null` when neither is set).
- Each weather object holds `rain`, `grit`, `wipe_dir` and:
  - `active`: `rain` or `grit` is above 0;
  - `running`: the droplets move (`rain` above 0 and `wipe_dir` not zero);
  - `wipe_axis`: the unit direction droplets run (`null` while they bead in place);
  - `wipe_speed`: the length of `wipe_dir` (0 while they bead in place).
- `draws`: the effective weather is active, so the pass records for this view.
- `pass`: the pass's row in the runtime renderer's frame graph: `registered`, `runs` (frames it
  was called in, idle or not), `failures`, `last_frame`, `last_error`, `last_cpu_ms`; `null` in an
  app without the runtime renderer.
- `counters`: process-wide since start: `views_recorded` (views the pass drew into),
  `views_idle` (views with no active weather, which record nothing), `copy_skipped` (views whose
  frame copy could not be made, left unchanged), `target_skipped` (views whose target was not an
  HDR float format, left unchanged).

### `render.set_lens_weather`

Params:

- `entity`: the camera (default the active window camera).
- `rain`: 0–1.
- `grit`: 0–1.
- `wipe_dir`: `[x, y]`, finite, at most 4 long.
- `remove`: `true` removes the camera's `LensWeather`; it takes no other values.

Values not given keep the component's current ones; a new component starts from
`rain: 0, grit: 0, wipe_dir: [0, 0]`. Every value is checked before anything changes.

Result: `{ entity, created, removed, before, after }`: `created` is true when the call inserted
the component, `before` and `after` are weather objects as above (`null` when absent).

Example:

```json
{"jsonrpc":"2.0","id":1,"method":"render.set_lens_weather",
 "params":{"rain":0.6,"grit":0.0,"wipe_dir":[0.0,-1.0]}}
```

then

```json
{"jsonrpc":"2.0","id":2,"method":"render.lens_weather","params":{}}
```

reports `draws: true`, `effective.wipe_axis: [0, -1]` and
`effective.wipe_speed: 1`, and the next screenshot shows droplets running down the frame.

## Errors

Every error carries `data.reason`:

| Reason | Code | When |
|---|---|---|
| `camera_missing` | F0003 | No `entity` given and there is no window camera. |
| `not_a_camera` | F0003 | `entity` is not a camera. |
| `unknown_field` | F0002 | A param the method does not take. |
| `invalid_value` | F0002 | `rain` or `grit` outside 0–1 or not a number, `wipe_dir` not `[x, y]`, not finite or longer than 4, `remove` not a boolean, or `remove: true` with other values. |
| `nothing_to_remove` | F0003 | `remove: true` on a camera without a `LensWeather`. |

## Clock and limits

- Droplets move on a frame-locked clock: 60 frames are one second, whatever the real frame rate.
  Below 60 fps they move slower on screen; a captured or replayed run shows the same droplets at
  the same frame.
- The run is the elapsed time times the speed, not an accumulated position: changing `wipe_dir`'s
  length mid-rain jumps the droplets to where the new speed would have put them.
- The pattern repeats after 64 lattice rows of travel and after 64 droplet cycles (160 s).
- An active view costs two copies of its color target per frame (the frame's own copy for passes
  that write color, and the pass's source copy) and one full-screen draw.
