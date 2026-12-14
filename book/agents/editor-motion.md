# Editor motion: overlay fades

The editor's overlays follow the motion rules in
[Editor preferences, keymap, layout and project settings](editor-preferences.md) (ADR-8705): windows, popups,
menus and tooltips opened by the pointer fade in over 100 ms, and everything else appears at full opacity in its
first frame. This page covers the fade-out of menus and popups (ADR-12877), the optional backdrop blur behind
overlays (ADR-12879) and the read-only method that reports both fades and the blur.

## Fade-out rules

- **Menus and popups only.** Popups, menus, combo-box lists and context menus (foreground layers) fade out;
  windows and tooltips disappear in the frame they close.
- **Closed by the pointer.** The fade-out runs when the overlay closes while the editor is in pointer modality
  and a press or release made after the overlay opened lies within 0.5 s of the close (a click outside, a click
  on a menu item). A close by the keyboard (Escape, Enter), by an agent call or by a program is instant.
- **100 ms linear**, from full opacity to none: the closing overlay keeps its last drawn picture, painted with
  an opacity of `1 - age / 0.1 s`, and is dropped once it is invisible.
- **Paint only.** The fading picture is never hit-tested: the pointer, the keyboard and agents act on what is
  under it at once. Agents never need to wait for a fade-out.
- **Reduced motion.** Under `appearance.reduced_motion` nothing fades in or out; a closing copy in flight is
  dropped on the next pass.
- **Closed during its fade-in.** A menu closed while it still fades in fades out from the opacity it last drew
  at, at the same rate, so it never brightens and is gone sooner.
- **Reopening** the same menu during its fade-out drops the fading copy; the new one fades in from 0.
- **Bounded cost.** A layer with more than 4096 shapes closes without a fade-out; paint callbacks (viewport
  images) are not copied. The work runs under the `brand_motion::fade_overlays` tracing span.

## Backdrop regions

Every open or closing overlay reports a backdrop region: its screen rectangle, its current opacity and the blur
radius it uses (8 points; 0 under reduced motion).

## Backdrop blur

With the `appearance.overlay_blur` preference on (Preferences → Appearance → "Blur behind overlays", off by
default), windows, menus, popups and tooltips in the main editor window show the editor behind them blurred
through a translucent window fill (ADR-12879):

- **Blur radius** 8 points (a Gaussian sigma, scaled to physical pixels and capped at 64 pixels).
- **Fades with the overlay.** An overlay fading in or out blurs at its current opacity, so the blur appears
  and disappears with it; a menu closing with the pointer keeps its blur on its fading picture.
- **Stacked overlays.** Each overlay's blur sees everything drawn before it, including the overlays under it.
- **Off under reduced motion**, and off when the renderer cannot read back its target (no GPU device, or a
  multisampled or uncopyable surface): overlays then keep their opaque fill.
- **Bounded cost.** At most 8 overlays blur in one frame; the rest keep an opaque fill. Each blurred overlay
  costs a copy of the frame drawn so far, a downsampled two-pass blur and a separate GPU submission. The work
  runs under the `overlay_backdrop::draw` tracing span.
- **Main window only.** Panels floated into their own OS windows draw opaque overlays.

Turn it on from an agent with `editor.prefs_set {"values": {"appearance.overlay_blur": true}}`
([Editor preferences](editor-preferences.md)), then read `backdrop_blur` and `backdrops_drawn` here.

## Agent method

| Method | What it does |
|---|---|
| `editor.overlay_motion` | The overlay fades on the last UI pass. Read-only; no params; no refusals. |

Result keys:

- `reduced_motion` (boolean): `appearance.reduced_motion` as the last pass applied it.
- `modality` (string): `pointer` or `keyboard`, the input that last drove the editor.
- `fade_ms` (integer): the fade length, 100.
- `open` (array): the overlays drawn on the last pass, each `{ layer, kind, opacity, fading }`. `layer` is the
  egui layer id (a number), `kind` is `window`, `popup` or `tooltip`, `opacity` is from 0 to 1 and `fading` is
  `true` while the overlay fades in.
- `closing` (array): menus and popups fading out, in the same shape; `fading` is always `true`.
- `backdrops` (array): `{ layer, rect, opacity, blur_points }` for each open or closing overlay; `rect` is
  `[min_x, min_y, max_x, max_y]` in points.
- `backdrop_blur` (boolean): the backdrop blur was on for the last pass (the preference on, reduced motion
  off and a renderer that can draw it).
- `backdrop_blur_drawn` (boolean): the last presented frame blurred at least one overlay.
- `backdrops_drawn` (integer): how many overlays the last presented frame blurred (0 to 8).
- `time` (number): the UI time of the last pass, in seconds.

Before the first UI pass the method reports empty lists, a time of 0 and the reduced-motion preference.

```json
editor.overlay_motion {}
→ {"reduced_motion": false, "modality": "pointer", "fade_ms": 100, "open": [], "closing": [{"layer": 1234, "kind": "popup", "opacity": 0.5, "fading": true}], "backdrops": [{"layer": 1234, "rect": [20.0, 20.0, 60.0, 60.0], "opacity": 0.5, "blur_points": 8.0}], "backdrop_blur": true, "backdrop_blur_drawn": true, "backdrops_drawn": 1, "time": 3.05}
```

The method has no error codes: it always answers with the last pass's state.
