# ReSTIR GI (hardware ray queries)

ReSTIR GI traces one cosine-distributed indirect ray per visible pixel, shades its hit from the
existing probe field and a shadow-tested sun, reuses path reservoirs temporally and spatially,
then runs the GI denoiser. It is a Desktop Ultra feature behind `RenderProfile::restir_gi` and is
**off in every preset**. The SDF-traced probes (the DDGI / Depth tier) remain the fallback. No
preset, default frame or golden changes when the switch is off (ADR-3349).

## Enable it before creating the device

Set the profile switch before the first window/headless device is created. Device creation then
requests `EXPERIMENTAL_RAY_QUERY` and `SHADER_F16` (the packed reservoir stores its normals and
radiance as f16). Hit attributes (normals and UVs) are fetched from global vertex and index
buffers via `instance_custom_data`, `primitive_index`, and hit barycentrics (ADR-16043,
ADR-16679), so `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` is no longer required. Enabling after device
creation cannot add `EXPERIMENTAL_RAY_QUERY` or `SHADER_F16`; the frame keeps the probe tier and
reports the reason. (The Metal default-on hold of ADR-8896 remains in place until verified on Mac.)

```json
{"jsonrpc":"2.0","id":1,"method":"render.set_restir_gi","params":{"enabled":true}}
{"jsonrpc":"2.0","id":2,"method":"render.restir_gi","params":{}}
```

A preset change replaces the profile and turns the switch off. The runtime's preset recognition
ignores the opt-in, so enabling it does not move unrelated terrain, foliage or water tiers.

The pass needs the main view, single-sample depth, a linear HDR target, an active probe field and
a built TLAS. The probes still update while ReSTIR GI is active: they supply hit radiance and the
fallback. Only the final DDGI screen lookup is replaced before the forward pass.

## Read the result

`render.restir_gi` returns:

- `enabled`: the active profile's switch.
- `preset`: the recognized preset name; runtime opt-in does not make it custom.
- `device`: `ray_query`, `vertex_return`, the HWRT reason and message, or null before the first
  device probe.
- `settings`: one initial ray per pixel, `temporal`, `history_cap`, `spatial_taps`,
  `spatial_radius_px`, `spatial_cap`, surface tolerances, `validation_interval`, and denoise
  settings.
- `frame`: null without a renderer. Otherwise:
  - `active` and `path` (`restir_gi` or `sdf_probes`);
  - `fallback`: null while active, else `{path:"sdf_probes", reason, message}`;
  - `frames`, `resets`, `resource_builds`, `bind_group_builds`, lookup `size`, and `last_error`;
  - `history.valid`: the next active frame can reproject reservoir and denoiser history;
  - `history.resets`: cumulative reset count;
  - `work`: the newest completed GPU counters, or **null** before asynchronous readback;
  - `total_work`: the sum of all completed readbacks;
  - `hit_material`: `average_albedo` (the hit reads the per-material average albedo, bindless off)
    or `texture_sampled` (the future bindless path that samples the albedo texture at a hit UV);
  - `memory`: every buffer and texture the feature created and still holds (see below).

`work` and `total_work` contain `rays`, `initial_rays`, `shadow_rays`, `visibility_rays`,
`temporal_reused`, `spatial_reused`, `history_rejections`, `validation_rejections`, `initial_hits`,
`sky_samples`, `sun_visible`, `probe_lum_sum` (whole-unit Rec. 709 sum at initial hits), and
`motion_rejections`.
Null does not mean zero work. Counters can be a few frames late and never block a frame.

### Memory

`frame.memory` lists every GPU buffer and texture ReSTIR GI created and still holds (ADR-10164).
It is a complete list, not a sample: a test compares it with the device wrapper's own count of
created buffers and textures and their bytes.

- `total_bytes`, `buffers`, `buffer_bytes`, `textures`, `texture_bytes`: exact sums and counts.
- `per_size_bytes`: the part sized by the internal render size, replaced when that size changes.
- `allocations`: one `{label, kind, bytes, per_size}` row per object. `kind` is `buffer` or
  `texture`. A texture's bytes are its texels times its format's bytes per texel.

An active frame holds 17 buffers and 4 textures: 4 fixed buffers (two parameter blocks and two
16-byte placeholders), 11 per-size buffers (two reservoir slots and the temporal scratch at 80
bytes per internal pixel each, five denoiser planes, the denoiser's block buffer and two counter
buffers), the hit-material table (32 bytes per draw, rounded up to a power of two) and the depth
G-buffer (one parameter buffer and four textures). The per-size part is 432 bytes per internal
pixel (400 in buffers, 4 in the block buffer, 28 in the G-buffer textures) plus 104 bytes of
counters: 854 MiB at 1920×1080, 1519 MiB at 2560×1440 and 3417 MiB at 3840×2160.

The list is empty until the feature first runs. It stays filled while a later frame falls back
(for example after `enabled:false`), because the objects are kept for the next active frame. A
device without ray queries never creates them and reports zero. The list does not include the
traced scene's acceleration structures or the probe field; those belong to their own owners
and are shared with the traced sun and the probe tier.

### Fallback reasons

| Reason | Why the probe tier was kept |
|---|---|
| `off` | The profile switch is off. |
| `no_ray_query` | The device has no hardware ray queries. |
| `no_vertex_return` | Legacy code retained for protocol compatibility; no longer emitted since global-buffer hit attributes removed the `vertex_return` requirement (ADR-16043, ADR-16679). |
| `secondary_view` | `restir_gi_fallback` returns this when asked with `main_view: false`. The frame recorder returns before that on a texture view and does not write it: the report stays the last main view (or the default `off` when no main view has run). |
| `multisampled` | The depth buffer has more than one sample, or the depth prepass is off. A one-sample frame with the prepass off is reported as `multisampled`: the frame sets `single_sample` only when `msaa_samples == 1` and the prepass ran. |
| `not_linear_hdr` | The pass needs the linear HDR target. |
| `no_probes` | The probe field is not active; the existing indirect path is unchanged. |
| `no_tlas` | No usable top-level acceleration structure was built. |
| `invalid_input` | A frame input or preparation step failed; `last_error` has details. |

Fallback is a valid result, not an RPC error. In particular, a device without ray queries draws
the ordinary probe frame; it does not silently run the compute BVH as ReSTIR GI.

## Change reuse or reset history

All setter fields are optional, but a call must name at least one:

| Field | Values | Effect |
|---|---|---|
| `enabled` | boolean | Opt in or return to the probe tier. |
| `temporal` | boolean | Enable or disable temporal reservoir reuse. |
| `spatial_taps` | integer 0–8 | Neighbor reservoirs per pixel (default 4; 0 disables spatial reuse). |
| `history_cap` | number 1–500 | Temporal reservoir sample cap (default 30). |
| `reset_history` | boolean | `true` resets reservoirs and denoiser history on the next active frame. |

```json
{"jsonrpc":"2.0","id":3,"method":"render.set_restir_gi","params":{"temporal":true,"spatial_taps":2,"history_cap":12}}
{"jsonrpc":"2.0","id":4,"method":"render.set_restir_gi","params":{"reset_history":true}}
```

The answer is `{before, after, note}`, with the same state shape as `render.restir_gi`.
An unchanged setting does not reset history. A changed reuse setting resets it once on the next
active frame. Camera cuts and resizes also reset it. Settings and explicit resets require a
`RuntimeRenderer`; changing only `enabled` requires just `RenderSettings`.

## Errors

| Code | Meaning |
|---|---|
| `F0002` | Bad parameters: a wrong type, unknown field, empty setter, `spatial_taps` outside 0–8, or `history_cap` outside 1–500. Nothing changes. |
| `F0003` | `RenderSettings` is missing, or a reuse-setting/history call has no `RuntimeRenderer`. Nothing changes. |

There is no `restir_gi_unavailable` error: unsupported hardware reports `frame.fallback`.

## Verify a frame

1. Enable before device creation and call `render.restir_gi`.
2. Confirm `device.ray_query` is true and `frame.active` is true (`device.vertex_return` is no
   longer required since ADR-16043 / ADR-16679).
3. Wait for several active frames; do not use wall-clock sleeps. A host test can render a fixed
   number of frames and then read the method again.
4. Check `history.valid`, counters and `fallback == null`. Wait for `work != null` when measured
   counters are required.
5. For a steady-state check, compare `resource_builds` and `bind_group_builds` across further
   fixed frames after warm-up. They must not increase with unchanged size and input objects.

## Limits

The estimate is intentionally biased: spatial normalization follows the papers' practical form,
and the resolve pass clamps the estimate's luminance to twice the primary surface's own probe
lookup. The cache is the pass's only radiance source, so the guard bounds a single diffuse
bounce by the local cache estimate; it exists because probes embedded in thin walls leak direct
light that a path-vertex lookup can read while a surface lookup reads dark (ADR-3349). In
sunlit thin-walled scenes the clamp can dim legitimately bright one-bounce paths.

The hit material response is the surface's average albedo: the path-hit outgoing radiance
multiplies the probe's irradiance-over-pi (and its no-coverage sky fallback) by the per-material
average albedo — the base-color factor times the albedo texture's linear mean, the same mean the
probe tier reads — and the sun term uses the same factor. It is computed once at material upload
and folded into the hit material record. The base color was previously applied only to the sun
term, so a dark surface's indirect estimate ran hot by 1/albedo, and a textured surface read its
flat base factor. The albedo **texture** is not sampled per UV yet: bindless textures are off in
every preset, so the hit reads the average. Sampling the texture needs a bindless table and a hit
UV recovered from `primitive_index` + `barycentrics` (naga 30.0.1 exposes both, plus
`instance_custom_data` and `instance_index`). `restir_gi_hit_albedo_error_is_measured` passes for
the constant-albedo fixture because a constant texture's mean equals its texel.

The lavapipe validation harness uses small fixed scenes, fixed seeds and fixed frame counts. Its
command is in the work report and in `crates/regia_pt/tests/restir_gi_validation.rs`.

## Object motion

A temporal reservoir stores its hit in world space. Camera motion is still the receiver
reprojection (previous UV minus current UV, then the depth and normal test). That test does not
see an object that moves while the receiver stays still: the connection to the old hit is empty
and stays unoccluded, so the previous frame's hit would be kept.

An opaque hit (`hit` instance id at least 1) is dropped when the surface at that world point has
moved farther than `HIT_MOTION_METRES` (0.05 m, ADR-4001). The confirm ray starts that far outside
the stored point along its outward normal and returns along the normal. A miss, a hit past the
threshold, or a different instance rejects the reservoir and increments `motion_rejections`. Those
rejects are also counted in `history_rejections`. A sky sample is left to the camera test. A still
surface keeps the reservoir when only the camera moves. The energy guard and the probe radiance
source are unchanged; the hit material response now applies the base color to the probe term as
well as the sun term.


The reservoir also stores the selected hit in object space. If the same instance still covers the
old hit, its current transform moves that original material point back into world space. A
Euclidean displacement above 0.05 m rejects reuse, including motion tangential to an overlapping
surface. Camera motion does not enter this world-space displacement. Vertex deformation with
an unchanged instance transform is not tracked. The packed reservoir is 80 bytes (five `vec4`:
visible, hit, object-hit and weights as f32; the two octahedral normals and the HDR radiance as
f16); there is no persisted format change.

The object-motion acceptance fixture measures reservoir behavior with denoise `alpha_color = 1`
and no à-trous iterations. The production denoiser settings are unchanged; its separate temporal
filter can retain earlier lighting even after a reservoir has been rejected.

Work readback samples completed frames; `total_work` sums those snapshots. A rejection confined
to one frame can fall between snapshots. To verify `motion_rejections`, use a fixed sequence
of sustained object motion and read the completed work after several frames. The single-move
image acceptance remains a separate frame-0/frame-1 comparison.

## Cost

Measured on an RTX 5080 (Vulkan, Gen5 x8 link, interleaved off/on frames, GPU timestamps;
ADR-10164). Delta is the frame's GPU time with ReSTIR GI on minus off. Held MiB reflects the packed
80-byte reservoir (ADR-15173). The table predates the denoiser's third accumulation slot, which adds
16 bytes per output pixel: 32 MiB at 1920×1080, 56 MiB at 2560×1440 and 127 MiB at 3840×2160.

| Preset | Output | Internal size | Delta ms | Held MiB |
|---|---|---|---|---|
| DesktopHigh | 1920×1080 | 960×540 | 8.58 | 854 |
| DesktopHigh | 2560×1440 | 1280×720 | 15.33 | 1519 |
| DesktopHigh | 3840×2160 | 1920×1080 | 35.54 | 3417 |

A device without ray queries with hit-vertex return keeps the probe tier, does no ReSTIR GI work
and holds nothing. To measure your own card, run
`cargo test -p regia_render --test restir_gi_cost -- --ignored --nocapture --test-threads=1`
(`REGIA_RESTIR_GI_COST_SIZES=1920x1080,2560x1440` picks the output sizes). It prints a table per
preset and output size and makes no timing assertion.
