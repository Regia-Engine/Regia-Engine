# Sun cascade splits

The sun's shadows come from up to four cascades: shadow maps that each cover a slice of the view, from the
near plane out to the shadow range. By default the renderer places the slices itself with the practical
split scheme (a blend of even and logarithmic spacing), capped on a 16-300 m ladder. A game that knows its
views can place them by hand instead: a flight game may want a long last cascade, a top-down game four short
ones. ADR-14592.

| Method | Permission | What it does |
|---|---|---|
| `render.get_csm_splits` | read | `{ splits, far_planes, max_m }`; `splits` is `null` for the automatic layout, `far_planes` the cascade far planes the last frame drew with. |
| `render.set_csm_splits` | edit_scene | `{ splits }`: four increasing far planes in meters, or `null` for the automatic layout; answers `{ before, after }`. |

```sh
regia agent call render.get_csm_splits '{}' --project <project>
regia agent call render.set_csm_splits '{"splits": [5, 15, 40, 100]}' --project <project>
regia agent call render.set_csm_splits '{"splits": null}' --project <project>
```

- Entry `i` is where cascade `i` ends with four cascades, measured along the view from the camera. The last
  entry is the shadows' reach.
- With fewer cascades (the tier's `csm_cascade_count`) the last entry stays the reach and the first ones are
  the inner splits. One cascade ends at `splits[3]`. Two end at `splits[0]` and `splits[3]`. Three end at
  `splits[0]`, `splits[1]` and `splits[3]`.
- Example: three cascades ending at 16, 64 and 256 m are `[16, 64, 128, 256]`, since the third entry is not
  read with three cascades (it only has to lie between its neighbors). The same list at four cascades
  ends them at 16, 64, 128 and 256 m, and at one cascade the single map reaches 256 m.
- Cascade 0 always starts at the camera's near plane.
- Each frame clamps the planes to its own shadow range: the view's far plane, the
  [sun shadow range](sun-shadow-range.md), the lite tier's 40 m and the 4 km cap. With a far plane of 30 m,
  `[5, 15, 40, 100]` draws `[5, 15, 30, 30]`, so the outer cascades collapse onto the far plane and never
  reach past it.
- `far_planes` is the readout: after a frame it holds exactly what the shadow pass used, one entry per
  cascade. It is empty before the first frame with sun shadows.
- The renderer refuses a layout whose entries are not finite, not above 0, not increasing or above 4000 m,
  and keeps the old setting. The agent answers `invalid_params` with the bad entry named.
- It is **off by default** and not saved, so default frames are unchanged. It applies from the next frame.
  A new layout drops the cached cascades, so the next frame redraws every cascade.
- In Rust: `FrameRenderer::set_csm_splits(Some([5.0, 15.0, 40.0, 100.0]))` (through `RuntimeRenderer`)
  returns `Result<(), CsmSplitsError>`; `FrameRenderer::csm_far_planes()` reads back the planes.

## Errors

- `F0003` (not found): the app has no runtime renderer.
- `invalid_params` (`F0002`): `splits` is missing, not four numbers or `null`, or an invalid layout.

## See also

- [Sun shadow range](sun-shadow-range.md): cap the reach without placing the splits.
- [Shadow stability](shadow-stability.md): how cascades stay still as the camera moves.
