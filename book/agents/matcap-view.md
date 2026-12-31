# Matcap viewport mode

Matcap (material-capture) viewport mode (`DebugViewMode::Matcap`, ADR-15975) shades every surface
purely from a spherical capture image indexed by its view-space shading normal (with normal maps
applied), independent of scene lights, shadows, sky, fog, exposure and post-processing. It is
designed for silhouette, surface-flow, normal-map and sculpting inspection in the editor and in
out-of-process tools using Regia as a library.

## How it shades

- Each fragment transforms its world-space shading normal `n` (after vertex normal interpolation,
  double-sided flip, tangent-space normal maps and material-graph normal evaluation) into view space
  and maps it onto the unit disk inscribed in `[0, 1]²`:
  `u = view_n.x * 0.5 + 0.5`, `v = -view_n.y * 0.5 + 0.5` (Sloan et al. 2001).
- Direct lights (sun, extra directional lights, point/spot/area lights), indirect lighting (IBL,
  DDGI, baked GI, ambient volumes), shadows, emission, surface weather, fog, clouds, sky dome,
  exposure (manual EV100, auto-exposure, exposure zones) and the post-processing stack (tonemapping,
  bloom, vignette, grading, DOF, motion blur, TAA/TAAU/TSR/FSR3/SGSR, SSAO/SSGI/SSR) are bypassed.
- The background clears to a fixed neutral dark grey (sRGB `[0.18, 0.18, 0.18]`, or the scene's
  `PostSettings::clear_color` without exposure or tonemapping) so changing lights or exposure never
  alters background pixels.

## Built-in presets and session-custom images

Five built-in 256×256 sRGB matcaps are generated deterministically at start-up with rim-padded
sphere projection:

| Preset | Label | Character |
|---|---|---|
| `clay` | Clay | Warm studio sculpting clay with soft key light and cool rim (default) |
| `grey_clay` | Grey clay | Neutral mid-grey matte clay for unbiased silhouette and normal inspection |
| `ceramic` | Ceramic | Glossy ivory ceramic with crisp studio softbox highlights for ripple/normal detail |
| `chrome` | Chrome | High-contrast metallic reflection with studio horizon and overhead strip for curvature flow |
| `normal` | View normal | View-space normal sphere `(n_v * 0.5 + 0.5)` |

The preferred built-in preset is stored in the user's editor preferences (`viewport.matcap` in
`editor_prefs.ron`). A user-chosen custom image (PNG, JPEG, WebP, BMP or TGA in the editor; PNG in
the runtime agent) lives for the current session only and is never written to any project format.

## Editor methods

### `editor.set_matcap`

Selects matcap view mode and/or the active matcap texture for a viewport pane.

| Parameter | Type | Required | Description |
|---|---|---|---|
| `pane` | integer | no | Pane index `0..=3` (defaults to perspective or active pane). |
| `view` | string | no | Pane kind: `perspective`, `top`, `front`, `side`. |
| `enabled` | boolean | no | `true` switches the pane to `matcap`; `false` switches back to `lit`. |
| `view_mode` | string | no | Explicit view mode name (e.g. `matcap` or `lit`); overrides `enabled`. |
| `preset` | string | no | Built-in preset: `clay`, `grey_clay`, `ceramic`, `chrome`, `normal`. |
| `path` | string | no | Path to a user-chosen matcap image for the session. |
| `png_base64` | string | no | Standard base64-encoded matcap image for the session. |
| `label` | string | no | Optional display label for a custom session matcap. |

Pass at most one of `preset`, `path` or `png_base64`. When neither `enabled` nor `view_mode` is
supplied and a matcap source is given, the target pane switches to `matcap`.

Result:

```json
{
  "pane": 0,
  "view_mode": "matcap",
  "matcap": {
    "kind": "builtin",
    "preset": "clay",
    "label": "Clay",
    "width": 256,
    "height": 256
  },
  "presets": ["clay", "grey_clay", "ceramic", "chrome", "normal"]
}
```

### `editor.get_matcap`

Returns the same object for the target pane (`pane?`, `view?`) without mutating state.

`editor.set_viewport { "view_mode": "matcap" }`, `editor.capture_viewport { "debug_view": "matcap" }`
and `editor.model_preview { "debug_view": "matcap" }` also select matcap mode.

## Runtime agent methods

### `render.set_matcap` and `render.get_matcap`

For headless or game runtimes using `RenderPlugin`:

- `render.set_matcap { enabled?, preset?, path?, png_base64?, label? }` updates `DebugView` and
  `MatcapSettings` and returns `{ active, mode, matcap: { kind, preset, label, width, height }, presets }`.
- `render.get_matcap {}` reads the current matcap state (`F0003` when no `DebugView` resource is present).
- `render.set_debug_view { "mode": "matcap" }` and `render.get_debug_view {}` also include `"matcap"`.

`path` is relative to the project; an absolute one must lie under the allowed roots of
[Request paths](safety.md#request-paths) (`path_outside_project` otherwise). The file is a regular file of at most
256 MiB.

Invalid parameters (unknown preset, multiple image sources, invalid base64, unreadable path,
zero/oversized dimensions) return `F0002` without mutating state.

## Editor View menu

Open the viewport toolbar's **View** menu and pick **Matcap** to switch the active pane, or open
**View ▸ Matcap image** to choose a built-in preset, load a custom image for the session
(**Load custom image...**), or reset to **Clay**.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide.

```json
editor.get_matcap {}
editor.set_matcap { "enabled": true, "preset": "clay" }
editor.set_matcap { "enabled": false }
render.get_matcap {}
render.set_matcap { "enabled": true, "preset": "ceramic" }
render.set_matcap { "enabled": false }
```
