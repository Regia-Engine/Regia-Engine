# Aurora (agents)

ADR-16556. Code: `regia_render::AuroraSettings`, `regia_render` aurora pass.

The auroral curtain is a thin emission layer between 100 km and 250 km. It is a runtime resource, not an
`AtmospherePreset` variant and not a field of the level atmosphere, so existing levels, exhaustive matches and
golden frames stay as they are. The night entry beside the atmosphere presets is `AuroraSettings::night()`
(enabled, 20 kilorayleighs, band near 67°N). The default resource is off.

The 557.7 nm oxygen line peaks near 130 km, the 630.0 nm line near 230 km, and a faint 427.8 nm edge near 108 km.
A column of 1 kR at 557.7 nm is about 2×10⁻⁴ cd/m². Daylight does not switch the pass off: the sky's own radiance
hides the curtain. A mobile tier skips the pass unless `allow_mobile` is set, and then uses fewer steps and a
coarser target.

This is the sky.aurora get/set surface.

## sky.aurora_get

Read-only. Returns the resource, or the defaults when it has not been inserted.

```
sky.aurora_get
```

```json
{ "jsonrpc": "2.0", "id": 1, "method": "sky.aurora_get", "params": {} }
```

Result fields: `enabled`, `intensity_kr`, `band_latitude_deg`, `direction_deg`, `speed`, `color_mix` (three weights
or null), `allow_mobile`, `time_s`, `time_locked`.

## sky.aurora_set

Edit-scene. Starts from the current resource (or the defaults), applies `preset` when it is present, then each
other field overrides that result. `preset` is `"night"` or `"off"`. Setting `time_s` locks the phase unless
`time_locked` is also in the call. `color_mix: null` clears the line-weight override.

```
sky.aurora_set { "preset": "night" }
```

```json
{ "jsonrpc": "2.0", "id": 1, "method": "sky.aurora_set", "params": { "preset": "night", "intensity_kr": 20 } }
```

Limits, checked before the handler: `intensity_kr` in 0..=100, `band_latitude_deg` in −90..=90, `direction_deg` in
−360..=360, `speed` in 0..=2, `time_s` in 0..=86400, and every number inside `color_mix` in 0..=8. A value outside
those limits is `F0002`.

| Code | When |
|---|---|
| `aurora_bad_preset` | `preset` is missing as a string, or is not `"night"` or `"off"`. |
| `aurora_bad_color` | `color_mix` is not three finite numbers (and not null). |
| `F0002` | A parameter has the wrong type, or a number is outside its limit. |
