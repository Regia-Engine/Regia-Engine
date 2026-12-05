# HDR colour check

`seeing.hdr_check` answers one question with numbers: is the frame's lighting finite? (ADR-10908.) An RGBA8
screenshot cannot prove it. The unorm conversion turns a NaN into black or white and an infinity into white, so a
broken pixel looks like an ordinary dark or bright one. This method reads the post stack's linear input back as
raw floats, before exposure, bloom and the tonemap, and counts the components that are NaN or infinite.

```json
seeing.hdr_check { "width": 640, "height": 360 }
→ { "width": 640, "height": 360, "pixels": 230400,
    "non_finite_components": 0, "non_finite_pixels": 0, "first_non_finite": null, "finite": true,
    "min": [0.0, 0.0, 0.0], "max": [5120.5, 4870.0, 4402.25], "mean_luminance": 912.4 }
```

## Parameters

- `width`, `height`: the capture size, 16 to 4096 (default 640 × 360).

## What the result holds

- **`non_finite_components`**: how many colour components (R, G or B) are NaN or infinite. `0` on a finite frame.
- **`non_finite_pixels`**: how many pixels have at least one such component.
- **`first_non_finite`**: `[x, y]` of the first such pixel in row-major order (top row first), or `null`.
- **`finite`**: `non_finite_components == 0`.
- **`min`, `max`**: per-channel range over the finite pixels, in cd/m² (the frame's photometric units).
  Signed finite values are preserved. If no pixel is finite, both ranges are `[0, 0, 0]`.
- **`mean_luminance`**: Rec. 709 luminance averaged over the finite pixels.
- **`width`, `height`, `pixels`**: the size of the HDR target. That is the internal render size, so with an
  upscaler it is smaller than the request.

Nothing is clamped or replaced. The values are the target's floats divided by the frame's pre-exposure. A NaN stays
a NaN, including on an `Rg11b10Ufloat` target. Before ADR-10908 that format's NaN read back as an infinity. It
still counted as non-finite.

## The same check from Rust

A host or a test runs the same steps without the agent:

<!-- ignore-reason: needs a GPU device and a rendered frame -->
```rust,ignore
renderer.request_hdr_capture();                 // arm: the next frame copies its HDR input
renderer.render_into(&device, &scene, target)?; // or render_offscreen
let hdr = renderer.take_hdr_capture(&device)?;  // Option<HdrCapture>; None without a post stack
let bad = hdr.as_ref().map_or(0, |h| h.non_finite_components());
```

`HdrCapture` also has `non_finite_pixels()` and `first_non_finite()`. The copy is opt-in. A frame that did not ask
copies nothing. `take_hdr_capture` also cancels a pending request if no copy was recorded, so a
failed HDR check cannot capture an unrelated later frame. Request again to capture a later frame.

## What a non-zero count means

The forward shader zeroes a NaN it computes itself before it writes the HDR target (`finite_or_zero`). A lighting NaN
in a forward draw therefore shows as a black pixel, not as a NaN. A count above 0 comes from one of these:

- a pass after the forward pass (decals, the lens effects, an extension pass at `before_post`);
- an infinity: the forward clamp is `6.0e4`, and a pass after it can overflow the half float;
- a compute pass that writes the target directly.

Look for black specks in `seeing.screenshot` too: they are the forward shader's zeroed NaNs.

## Errors

| Code | When | Fix |
|---|---|---|
| `hdr_check_no_device` | The app has no render device. | Run it in an app with `regia_render::RenderPlugin`. |
| `hdr_check_no_frame` | No runtime renderer. | Step one frame (`play.step`) and call again. |
| `hdr_check_no_hdr_target` | The view renders without a linear HDR target (post processing off). | Turn the post stack on. |
| `hdr_check_render_failed` | The GPU readback failed. | Check the log for the GPU error. |

`seeing.hdr_check` also passes on the offscreen render's own errors, for example `F0011` when there is nothing to
render.

Check it worked: on a scene you trust, `finite` is `true` and `max` is in the range the scene's lights give (a
sunlit ground at about 1000 to 10000 cd/m²).
