# MetalFX setup and proof

MetalFX is Apple's upscaler (ADR-16909). It is part of macOS 13 and later, so there is no SDK to install, no
library to ship and no path to set. It is optional: build with the `regia/metalfx` feature (or
`regia_render/metalfx`). The feature compiles on every target, and on any other system than macOS it reports
`sdk_not_bundled`.

1. Build the game on a Mac with `regia/metalfx`. `REGIA_METALFX=0`, `off` or `false` turns MetalFX off at start.
2. Read the `metalfx` row of `render.get_upscalers` (`render.get_capabilities` has the same rows in `upscalers`).
   `available` is true on a Metal device whose GPU supports the temporal scaler. Otherwise `unavailable_code` is
   the one code to act on.
3. Select it with `render.set_upscaler {"backend": "metalfx", "quality": "quality"}`. Nothing selects MetalFX on its
   own: every profile keeps its built-in upscaler until a host or an agent asks for MetalFX.
4. Query `vendor_frame.render_preferred` and `render_range` for the render size. The modes keep the ratios of the
   built-in table, moved inside the input scale the device accepts (`runtime.input_scale`). macOS 13 cannot be asked
   for that range, so 1.0 to 2.0 is assumed there and Ultra Performance renders at half the display size, not a third.
5. After a frame, `vendor_frame.active` must be true to count as MetalFX evidence. A fallback is not proof.
6. To check the fallback on any machine, use `render.set_vendor_upscaler {"vendor": "metalfx"}`. It keeps the
   selection where MetalFX cannot run, and each frame then runs the built-in upscaler.
7. Capture matching views with `seeing.screenshot`, and read `play.hitch_report` for timing. Record the Mac, the macOS
   version, the display size, the mode and the frame report.

## The runtime row

The row's `runtime` has the fields of every vendor (`state`, `env_var`, `library_names`, ...) and these. `library_names`
is always empty and `env_var` is `REGIA_METALFX`, the switch in step 1: it names no directory.

| Field | Meaning |
|---|---|
| `binding_built` | True when this build contains the binding: the `metalfx` feature on macOS |
| `temporal` | Whether the device supports the temporal scaler, the one the frame uses. `null` before a device was asked |
| `spatial` | Whether the device supports the spatial scaler. `null` before a device was asked |
| `input_scale` | `{ min, max }`: the display ÷ render range the temporal scaler accepts, or `null` |
| `code` | Why MetalFX is not usable, or its last failure; `null` when there is none |

| `code` | Meaning |
|---|---|
| `disabled_by_env` | `REGIA_METALFX` turned MetalFX off |
| `not_metal` | The device runs on another backend; the availability reason is `needs_metal` |
| `temporal_unsupported` | The GPU has no temporal scaler; the availability reason is `runtime_reports_unsupported` |
| `create_failed` | Metal made no scaler for the sizes asked for |
| `encode_failed` | A texture was not a Metal texture of the render device, or no command buffer was open |

A failure leaves the built-in upscaler running. Three evaluate failures in a row turn MetalFX off until it is selected
again.

## Inputs

The temporal scaler gets the frame's color, depth, motion vectors, projection jitter, exposure and reset. Color is
`Rgba16Float`, depth `Depth32Float`, motion `Rgba16Float`. A profile with another scene color format, multisampling or
no TAA runs the built-in upscaler. The reactive and transparency masks are not passed yet, so a translucent object can
trail more than with TSR or FSR 3. Dynamic resolution moves the render size without creating a new scaler.

## The spatial scaler

`regia_render::upscaler::vendor::metalfx::MetalFxSpatial` enlarges one finished image, without depth, motion or
history. It is a library entry point: no agent method runs it, and it never replaces the temporal scaler. The frame
does not use it.

## Tests

The first command runs on any machine. The second needs a Mac; it compares MetalFX with the built-in TSR on the same
jittered frames, and checks the output size, that no value is NaN, and the direction of the motion vectors.

```text
cargo test -p regia_render --lib metalfx
MTL_DEBUG_LAYER=1 cargo test -p regia_render --features metalfx --test metalfx -- --nocapture
REGIA_VENDOR_CONFORMANCE=metalfx cargo test -p regia_render --features metalfx --test vendor_conformance
```

See [Upscalers](upscalers.md) for the methods, the reasons and the conformance checklist.
