# Blend order and authored light looks

Partner requests R59/R62/R68/R69, ADR-11038. These controls are runtime state. The host inserts
components after loading a scene; agent changes are not saved into scene files.

`render.looks { entity }` reads the effective inherited `sort_bias`, the entity's
`spot_lobes` (or null), its `point_falloff` (`mode: physical` or `polynomial` with
`coefficients` and `reference_distance`), its material's `fog_mode` (`full`,
`extinction_only`, `off`, or null without a mesh) and `unlit_fog` (whether the entity
carries the `UnlitFog` marker).

`render.set_looks` accepts `entity` plus any of:

- `sort_bias`: signed 32-bit integer. Lower orders draw first, then meshes in each
  order sort back to front. A nonzero order makes the view use sorted transparency
  even when OIT was requested (`render.oit.frame.reason: blend_order`); clearing
  the orders restores OIT. Zero restores ordinary depth sorting. Opaque draws
  and the dedicated `sky_layer` ignore the order. It inherits through `ChildOf`
  like the other `RenderOverride` fields, and preserves the entity's other overrides.
- `spot_lobes`: `{ diffuse_color?: [r,g,b], specular_color?: [r,g,b], cone_falloff?: n }`,
  on a `SpotLight`. Colors are absolute linear RGB (0..=1e6), replacing its single
  color separately for each lobe. A new agent component starts with the spotlight's current color for both lobes and an
  exponent of one; omitted fields keep the component's values. The cone exponent
  is finite in 0..=128: `pow(clamp((cos(theta)-cos(outer))/(cos(inner)-cos(outer)),0,1),n)`.
  Larger exponents narrow the shoulder; outside stays zero and inside stays one.
  Zero gives full strength strictly inside the outer cone and zero outside/on its boundary.
  `null` removes it, restoring the spotlight's original single color and cone.
- `point_falloff`: `{ coefficients: [constant,linear,quadratic], reference_distance?: meters }`
  on a `PointLight`. Coefficients are finite, nonnegative, at least one positive;
  the agent accepts 0..=1e6. Reference distance defaults to 1 m and is in
  0.0001..=1e6. The reciprocal polynomial is normalized to one at the reference,
  then multiplied by the existing smooth cutoff window. A zero denominator
  saturates at 1e6. `null` restores physical attenuation. The Rust component
  `PointLightFalloff::Polynomial` uses the same fields.
- `unlit_fog`: boolean (ADR-14510). `true` adds the `UnlitFog` marker to the entity: its mesh
  draws base × vertex × texture color without lighting, then through the view's fog, so a
  distant baked-light prop or billboard fades into the haze like the lit world. `fog_mode` then
  reports the mode a lit surface with that material gets (`full` or `extinction_only`; `off`
  when the material has `fog: false`), and `material.shading` reports the same. `false` removes
  the marker. It applies to the entity itself, not its children. On a Desktop High or Ultra
  HDR frame an opaque card is drawn again after the outdoor composite, so the composite does
  not haze it differently from a clear of the fog color. On Adreno GPUs the trimmed
  forward shader leaves the fog out and the surface draws plain unlit (ADR-15016). See
  [Unlit surfaces in fog](../user-guide/rendering.md#unlit-surfaces-in-fog).

All fields validate before any change. `F0002` means an invalid type, range,
missing required field, wrong light kind, or feed-owned edit. `F0003` means a
missing entity. No new error codes are added.

```json
{"method":"render.set_looks","params":{"entity":4294967301,"sort_bias":-10}}
{"method":"render.set_looks","params":{"entity":4294967302,"spot_lobes":{"diffuse_color":[1,0.3,0.1],"specular_color":[0.1,0.3,1],"cone_falloff":3}}}
{"method":"render.set_looks","params":{"entity":4294967303,"point_falloff":{"coefficients":[0,1,0],"reference_distance":1}}}
{"method":"render.set_looks","params":{"entity":4294967304,"unlit_fog":true}}
```

After the `unlit_fog` call, `render.looks {entity}` reports `unlit_fog: true` and, for an
unlit material with fog on, `fog_mode: full`. With dense fog set (`render.set_fog`), a
`seeing.screenshot` shows the far surface at the fog color and the near one at its own color.

Check that `render.looks {entity}` reports `sort_bias: -10`, then take a `seeing.screenshot`
of the overlapping backdrop and letters. A sort-only override keeps its shader
lanes and coverage unchanged; it does not turn an opaque mesh into a blend.
The editor's `editor.set_render_override` also accepts and reports `sort_bias`.

With `CpuMaterial::alpha_mode == ALPHA_ADDITIVE`, fog multiplies the source by
transmittance and adds no in-scatter: a black additive contribution leaves the
already fogged background unchanged. Both flat fog and aerial height fog use
this rule, as does precipitation extinction. `fog: false` still disables these
terms. `material.shading` reports `fog_mode` too. The separate volumetric-fog
frame composite is unchanged.

Low-level hosts pass `ExtractedRenderOverrides::keys` to
`FrameRenderer::set_render_overrides`, and `ExtractedFrame::light_extras` to
`FrameRenderer::set_light_extras`. The regular runtime does this automatically.
For standalone scenes set `LightExtras::spot_lobes` / `point_falloff` by the
original `local_lights` index; selection maps them to uploaded indices. Shared
terrain lighting consumes the same records. The shared GPU record stride is
96 bytes; custom buffer providers use `SHARED_LIGHTS_LIGHT_BYTES`.

Verification: `partner_looks` exercises full, Low and High forward shading with both per-object and GPU-driven submission,
component extraction, budget reordering and clearing; `restir_di_gpu` compares
authored light math against the CPU reference. Held-view tests ensure order/light edits invalidate cached composites and equal light tables keep reuse. Reference-image blessing belongs
to the integration lead.

Offscreen `seeing.screenshot` captures consume these same extracted tables without a window
or texture-target camera (ADR-11067). `render_looks_agent` checks before/edit/reset PNGs for
blend order, spotlight lobes and point falloff through the dispatcher, with fixed app steps,
`play.wait_until` and `play.expect`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
render.looks {"entity": 1}
```
