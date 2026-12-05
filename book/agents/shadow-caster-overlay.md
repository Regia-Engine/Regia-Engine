# Moving casters and the sun's shadow pages

The sun's shadow cascades are cached in pages (`FrameQuality::paged_sun_shadows`): a page is
redrawn only when a caster over it moves. Without help, a moving caster makes every caster on its
pages draw again, every frame it moves. The dynamic caster overlay (ADR-10118) avoids that: a caster
that moves leaves the cached pages, the static casters stay in a static depth layer, and each frame
only the pages under the moving casters are rebuilt, from a copy of the static layer with the
moving casters drawn over it. The shadow is the same as a full redraw, texel for texel.

The overlay is on by default and idle while nothing moves (it makes no static layer until a caster
first moves). It stays idle with two-phase shadow occlusion on (`render.set_shadow_occlusion`) and
under a shared draw without per-cascade keys. The local-light atlas, the near sun tile and the
translucency maps redraw as before.

## Reading it

`render.stats` (no parameters) reports the last main-view frame in `shadows.caster_overlay`:

| Field | Meaning |
|---|---|
| `enabled` | The host's switch (`FrameRenderer::set_shadow_caster_overlay`). |
| `engaged` | The overlay was engaged this frame: the static casters drew into the static layer. |
| `casters` | Casters in the overlay (they moved, and have not held still for 60 frames). |
| `demoted` | Casters that started to move this frame and left the static pages (their old pages redraw once). |
| `released` | Casters that left the overlay this frame (held still, left the scene or were drawn as clusters): their pages redraw once and they rejoin the static pages. |
| `static_pages` | Sun pages the static layer redrew this frame. |
| `overlay_pages` | Live pages rebuilt from the static layer with the moving casters drawn over them. |
| `overlay_jobs` | Overlay jobs per cascade (one per rebuilt page, one for a cascade rebuilt whole). |
| `static_caster_draws` | Caster draws per cascade into the static layer (or into the live map while idle). |
| `overlay_caster_draws` | Caster draws per cascade in the overlay jobs (each moving caster once per rebuilt page it touches). |
| `static_bytes` | Bytes of the static layer (one depth texture per active cascade). |

No error codes of its own: `render.stats` fails only without a renderer (`not_found`).

**Recipe: check that a moving unit stops redrawing the scene under it.**

1. Let a scene with paged sun shadows render with nothing moving. `render.stats`
   `shadows.caster_overlay.engaged` is `false` and `static_bytes` is `0`.
2. Move one unit every frame. On the first frame of the move, `demoted` is `1` and `static_pages`
   lists its old pages.
3. On every later frame of the move, `static_caster_draws` is `[0, 0, 0, 0]` and `static_pages` is
   `0`, while `overlay_pages` and `overlay_caster_draws` follow the unit.
4. Stop the unit. About a second later (60 frames) `released` is `1`, and the next frame
   `engaged` is `false` again.
5. Take `seeing.screenshot` during the move, then the same frame from a renderer with the overlay
   off: the pictures are the same.

## Costs

The overlay pays one depth copy per rebuilt page (a 256 by 256 page at 2048 texels per cascade)
and the moving casters' draws, instead of every caster on those pages. Its memory is one depth
texture per cascade, made the first time a caster moves. The work report of
`sprint-v08-shadow-caster-overlay` records the card and Steam Deck numbers.
