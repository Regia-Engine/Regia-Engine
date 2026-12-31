# Terrain virtual texture block compression

Whole-surface virtual-texture pages can be stored as BC3 instead of RGBA16F (ADR-16665). The
setting is off unless a host asks for it. Map E (horizon slopes) stays RGBA16F. A lighting or
relief cache stays RGBA16F. A device without `TEXTURE_COMPRESSION_BC` stays on today's path
and does not fail the frame.

## Settings

`terrain.set_vt` takes `block_compress` on the settings object. There is no new method.

- `false` (the default): the atlas is RGBA16F, 40 bytes per texel in whole-surface mode
  (671,088,640 bytes at the default 4096² atlas).
- `true` on a whole-surface cache, on a device that supports BC, with a slot side that is a
  multiple of 4: pages A–D are BC3 (1 byte per texel) and map E stays 8 bytes, so the atlas is
  12 bytes per texel (201,326,592 bytes at 4096²). The page bake writes an RGBA16F scratch,
  then a compute pass encodes it. Map B's shading normal is stored in 0..1 and the fetch
  undoes that. The scratch holds one frame's bakes in a single column, so `terrain.vt` can report
  fewer bakes and rebakes per frame than were set when the column would pass the device's texture
  size limit.
- `true` on a lighting or relief cache, or when the device has no BC: the atlas stays RGBA16F.
  `terrain.vt` `stats.block_compress` is whether the GPU atlas is actually BC3.
  `stats.encode_ms` is the encode compute time in milliseconds (0 without timestamps).

`RenderProfile` presets do not turn this on. Setting `TerrainBudget.vt_block_compress` does not
change `preset()`.

## Quality

The CPU encoders are the reference. The GPU BC6H encoder uses mode 11 only; the CPU one also tries
modes 12 to 14. The tests encode a known image and decode it with the asset decoders:

- BC1 and BC3: at least 35 dB on a smooth gradient, and on blocks where one channel falls while
  another rises.
- BC4 and BC5: at least 40 dB on the channels those formats store.
- BC6H: relative error at most 0.05 on a positive HDR ramp whose blocks stay within
  a factor of two.

A compressed whole-surface frame is compared with the RGBA16F atlas of the same view. The floor
is 35 dB. Debug view 96 is not a compressed output: its distance channel does not survive BC3.

## What stays the same

Frames with the flag off match the frames from before this setting existed. A missing BC feature
is not an error. `invalid_params` is unchanged: a bad settings value still uses that code.
