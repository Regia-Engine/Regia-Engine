# Brush stroke

`agent.guide { "topic": "brush-stroke" }` summarizes the methods on this page. Every editor brush
(terrain sculpt and paint, mesh paint, cloth and weight paint, foliage, grass density and scatter)
shares one stroke sampler. The sampler is off at the default settings, so each brush keeps the dab
placement it had before. Turning a control on resamples the pointer.

Settings are stored per brush id: `terrain`, `mesh_paint`, `cloth`, `foliage`, `grass`, `scatter`.
The editor saves them in the preference `brushes.stroke_settings`.

A mouse reports pressure `1`, tilt `0` and rotation `0`. Where the platform gives a pen reading,
pressure and tilt come from the window event. Rotation stays `0`: the windowing layer used here
does not report stylus twist.

## `editor.brush_stroke_state`

Reads one brush, or every brush when `brush` is omitted. Also returns the latest pen sample.

| Parameter | Meaning |
|---|---|
| `brush` | Optional. One of `terrain`, `mesh_paint`, `cloth`, `foliage`, `grass`, `scatter`. |

The result is `{ brushes, pen }`. `pen` has `pressure`, `tilt` (`[x, y]` radians), `rotation` and
`from_device`.

## `editor.brush_stroke_set`

Writes the fields it is given. Omitted fields stay as they are. Values outside the ranges below
are clamped, except `jitter_seed`, `radial_count`, `radial_axis` and `origin`, which are refused.

| Parameter | Meaning |
|---|---|
| `brush` | Required. One of the ids above. |
| `spacing` | Dab spacing as a fraction of the radius, from 0 to 4. `0.25` is the brush's previous spacing. `0` keeps a dab on each accepted sample. |
| `stabilizer` | Weight of the running average, from 0 to 0.95. `0` leaves the pointer unchanged. |
| `lazy` | Lazy-mouse rope length, in the same units as the stroke. `0` turns it off. |
| `jitter` | Position jitter as a fraction of the radius, from 0 to 1. |
| `jitter_seed` | Integer seed for `jitter`, from 0 to 4294967295. |
| `mirror_x` | Mirror across the plane through `origin` with normal X. |
| `mirror_y` | Mirror across the plane through `origin` with normal Y. |
| `mirror_z` | Mirror across the plane through `origin` with normal Z. |
| `radial_count` | Integer radial copies about `radial_axis`, from 1 to 32. `1` turns radial symmetry off. |
| `radial_axis` | Integer. `0` is X, `1` is Y, `2` is Z. |
| `origin` | Three finite numbers. The mirror planes and the radial axis pass through this point. |
| `pressure_size` | When true, pressure scales the radius down toward `min_size`. |
| `min_size` | Smallest radius fraction a light pen still draws, from 0 to 1. |
| `pressure_strength` | When true, pressure scales strength. The default is on. Mesh dabs already scale strength by pressure. |

## `editor.brush_stroke`

Expands `points` with the brush's saved settings and returns the dab list. `apply` defaults to
false. With `apply` true the method paints:

- `mesh_paint` paints the expanded dabs onto `entity`.
- `cloth` paints the expanded dabs onto the open cloth document, without spacing them a second time.
- `terrain`, `grass` and `scatter` feed the original `points` to the open terrain tool (begin,
  continue, end). The tool paints its own smear. The returned dab list is still the sampler's dabs.
  Grass sets density paint for the call; scatter sets scatter paint; both restore the tool's
  previous flags and pen pressure afterwards. The height tool keeps its current mode (raise, lower,
  flatten, and the rest).
- `foliage` cannot be painted from this method.

| Parameter | Meaning |
|---|---|
| `brush` | Optional. Defaults to `terrain`. |
| `points` | Required. Positions as `[x, y, z]`. At least one, at most 4096. |
| `pressures` | Optional. One pressure from 0 to 1 per point. A missing entry is 1. |
| `radius` | Optional brush radius. Default 1. Must be finite and positive. |
| `strength` | Optional brush strength, from 0 to 1. Default 1. |
| `spacing` | Optional absolute distance between dabs. Default a quarter of `radius`. This is not the saved fraction. |
| `apply` | Optional. When true, paint the stroke. Default false. |
| `entity` | Optional integer entity id. Required when `apply` is true for mesh, terrain, grass and scatter. |

Terrain, grass and scatter positions are world XZ (`x` and `z`). Symmetry is about `origin` in
that space. Mirror Y does not move an XZ stroke.

## Errors

| Code | When |
|---|---|
| `brush_stroke_unknown` | `brush` is not one of the six ids. |
| `brush_stroke_bad_value` | A field or a point has the wrong type, or an integer or `origin` is outside its range, or the stroke is empty or longer than the dab cap. |
| `brush_stroke_no_target` | `apply` is true and the brush has no target: mesh, terrain, grass or scatter without `entity`, cloth with no open document, or any foliage apply. |
| `editor_not_running` | The call reached a host with no editor. Connect to a running editor. |

`data.code` carries the same lowercase code.

<!-- example-calls (ADR-12468) -->
## Example calls

Run from the command line against a live editor session (`regia agent call <method> '<params json>'`). The values are illustrative: the method rows above describe each parameter.

```sh
$ regia agent call editor.brush_stroke_state '{"brush":"terrain"}'
$ regia agent call editor.brush_stroke_set '{"brush":"terrain","spacing":0.25,"stabilizer":0.3,"mirror_x":true}'
$ regia agent call editor.brush_stroke '{"brush":"terrain","points":[[0,0,0],[2,0,0]],"radius":1.5,"strength":0.8,"apply":false}'
```
