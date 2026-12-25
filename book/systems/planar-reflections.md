# Planar reflections

<!-- index: PlanarReflector -->
<!-- index: Planar reflection -->
<!-- index: Reflection::Planar -->
<!-- index: PlanarReflectionBudget -->

Screen-space reflections can only reflect what is already on screen: a pond loses the palm behind
the camera, the hill behind its near bank, and most of its mirror at grazing angles. A planar
reflection draws a second, smaller view of the world mirrored about the water plane, so anything
above the surface appears in the reflection wherever it is.

This page covers the view (ADR-14607) and how the water reads it (ADR-14835). Frames without a
`PlanarReflector` do not change.

## Opt a surface in

Add a `PlanarReflector` to the entity of a flat reflector (a water body, a floor mirror):

<!-- ignore-reason: `commands` and `pond` come from the reader's own system -->
```rust,ignore
use regia_core::glam::Vec3;
use regia_render::{PlanarReflector, Reflection};

commands.entity(pond).insert(PlanarReflector {
    reflection: Reflection::Planar {
        resolution_scale: 0.5, // of the main view
        max_distance: 120.0,   // meters from the camera to the surface's bounds
        clip_plane_bias: 0.05, // meters the clip plane sits above the surface
        reduced_quality: false, // one cascade and a small shadow map when true
        roughness_blur: 0.0,    // extra mirror blur per unit of roughness; 0 is one tap
    },
    half_extents: Vec3::new(12.0, 0.25, 8.0),
});
```

- **The plane** passes through the entity's origin, with the entity's local +Y as its normal: the
  side the reflection is seen from. Rotate the entity for a wall mirror.
- **The bounds** are the entity's local box of `half_extents` (X and Z span the surface; give Y a
  little thickness for waves). They decide whether the surface is in view and how far it is.
- **`resolution_scale`** sizes the view as a fraction of the main view (1/16 to 1).
- **`clip_plane_bias`** moves the clip plane up from the surface. Geometry below the clip plane is
  not drawn into the reflection; a few centimeters hide the seam where a bank or a post enters the
  water.
- `Reflection::ScreenSpace` (the default) keeps the surface on screen-space reflections.

The water body's own scene data (`WaterBody`, `WaterLook`) is unchanged: the opt-in is the extra
component, so saved levels keep loading as they are.

In the editor, select the entity and pick **Add component → Render → PlanarReflector**. The
inspector then shows `reflection` (a `Planar` variant with the five fields above; switch it to
`ScreenSpace` to opt back out) and `half_extents` (1 × 0.05 × 1 m by default). `PlanarReflectionDebug` is a resource and is set from the agent method below.

## When a view is drawn

Every frame, after the render-to-texture views, the engine plans the reflectors against the
primary window camera. A reflector gets a view only if all of these hold, checked in this order;
the first that fails is its skip reason, and the surface stays on screen-space reflections:

| Skip reason | Meaning |
|---|---|
| `off` | The frame's budget draws no planar views (Mobile and Steam Deck presets). |
| `behind_plane` | The camera is under the surface or closer to it than `clip_plane_bias`. |
| `too_far` | The camera is farther than `max_distance` from the surface's bounds. |
| `out_of_view` | The surface's bounds are outside the camera's view. |
| `budget` | Nearer reflectors already used the frame's views or texels. |

The survivors draw nearest first while the budget lasts.

The view's size is `resolution_scale` of the primary view's own rectangle: in split screen that is
the view's share of the window, and in a headless app that draws its views offscreen it is the
draw's size. While a window has no surface (the app is suspended or minimized) no window frame is
drawn, and no reflection view either.

## The budget

| Preset | Views per frame | Texels per frame |
|---|---|---|
| Desktop Low | 1 | 960 × 540 |
| Desktop High | 2 | 2 × 1920 × 1080 |
| Desktop Ultra, Cinematic | 2 | 2 × 1920 × 1080 |
| Mobile, Steam Deck | 0 (off) | 0 |

A customized render profile uses the platform's default preset's row. To set your own, insert the
budget as a resource; it wins over the preset:

<!-- ignore-reason: `app` is the reader's own `App` -->
```rust,ignore
app.insert_resource(regia_render::PlanarReflectionBudget { max_views: 1, max_texels: 640 * 360 });
```

`PlanarReflectionBudget::OFF` turns planar reflections off everywhere.

`RenderProfile.max_planar_reflectors` is the same cap: 0 on Mobile Low, Mobile High and the Steam
Deck, 1 on Desktop Low, 2 on Desktop High, Desktop Ultra and Cinematic. At most two reflectors
draw by default. The field replaces only the view count of the preset row (texels scale so one
view still costs one view's share). Changing it does not mark the profile as custom, so a Mobile
or Deck profile stays "the preset" when that is the only difference. Two ways turn planar
reflections on for those tiers: set `max_planar_reflectors` above 0, or insert a
`PlanarReflectionBudget` resource, which replaces the whole row.

## What the view draws

The view is a render-to-texture view with its own frame state and the reduced feature set of
those views (no temporal anti-aliasing, screen-space effects, probe updates or volumetrics, and no
bloom). It draws the opaque world, the sky and the fog through the mirrored camera. Translucent
surfaces (water, particles, decals) are left out, so a water surface never reflects itself and
reflections never recurse.

The image is stored left-right mirrored. Look it up projectively with the mirrored camera's
`clip_from_world` (it includes the flip), reported per reflector by `planar_reflection_stats()`
and the agent method below, from the texture view `view_id`
(`FrameRenderer::texture_target_view`).

## How the water reads it

A water body reads the reflection drawn for the camera it is seen from, when the body lies on the
reflector's plane. Plane and outline lakes qualify when their level is within 0.25 m of a horizontal
reflector. Ribbons, which fall along their length, keep screen-space reflections.

- **Ripple distortion.** The ripples bend the lookup: the point on the plane moves along it by the
  tilt of the rippled normal (up to 0.35 m), so the reflection wobbles with the surface.
- **Fallback.** Where the lookup leaves the image, the surface keeps its screen-space reflection
  and the sky. The planar image fades out over the outer 4 % of its edge, so there is no seam.
- **No recursion.** The reflection view is drawn without translucent layers, so the water never
  reflects itself.
- **Brightness.** The view is stored tonemapped, so the water inverts the tonemap approximately
  (mid grey is exact). Very bright highlights read a little dimmer in the planar reflection than in
  a screen-space one.

A frame drawn from another camera, such as a render-to-texture view, finds no reflection for its
camera and draws its water with screen-space reflections only.

## Drawing one view yourself

A host that drives `FrameRenderer` directly can draw a view without the component:

<!-- ignore-reason: `renderer`, `device` and `scene` are the host's own renderer state -->
```rust,ignore
use regia_render::{PlanarReflectionSettings, ReflectionPlane};

let frame = renderer.render_planar_reflection(
    &device,
    0, // reflection slot
    scene,
    ReflectionPlane::horizontal(0.0),
    &PlanarReflectionSettings {
        resolution_scale: 0.5,
        max_distance: 120.0,
        clip_plane_bias: 0.05,
        reduced_quality: false,
        roughness_blur: 0.0,
    },
)?;
let pixels = renderer.read_texture_target(&device, frame.view_id)?;
```

The renderer remembers the views it drew this frame. A water layer simulated afterwards in a frame
from the same camera (same eye and target) samples the view through
`TranslucentLayer::bind_planar_reflection`. `FrameRenderer::clear_planar_reflections` forgets them
all; call it once per frame before drawing new views (the engine's reflection system does).
A custom `TranslucentLayer` can implement `bind_planar_reflection` to read a
`LayerPlanarReflection` (the texture view, the mirrored `clip_from_world`, the plane and the size).

`plan_planar_reflections` applies the same view, distance and budget checks the engine uses.

## Mirror materials

After screen-space reflections, and also when they did not run, a fullscreen pass replaces pixels
of an opaque mirror (perceptual roughness under 0.01) that lie on a reflector plane. The pass
reads the first two reflections drawn for the same camera, ahead of the screen-space result and
the probes. Water still samples the most horizontal of those reflections itself; where water
covers a mirror, the water's own sample is what you see. A pixel on no reflector is copied
unchanged.

`roughness_blur` adds four taps around the projective lookup. The radius is
`roughness * roughness_blur * 0.015` in reflection-texture UV. Zero stays one tap. A calm mirror
stays sharp. Water does not use this blur: its ripples already bend the lookup.

`reduced_quality` is applied before the reflection camera aims. The reflection then draws with
directional shadows off, one cascade, a shadow map of at most 512, half the local shadow atlas,
and no contact or extra directional shadows. The texture-view feature set (no temporal
anti-aliasing, screen-space effects, probe updates, volumetrics or bloom) still applies.

The reflection view is culled with its own oblique frustum. When the view is a planar reflection,
occlusion runs against that view and is restored afterwards, so the main view's occlusion state
is unchanged.

`PlanarReflectionDebug` (`off`, `texture`, `corner`) is a resource. `texture` writes the
reflection colour on every pixel of a reflector. `corner` also blits the first reflection into
the top-left quarter. The agent method `render.planar_reflection_debug` sets it.

## Known limits

- Water reads a horizontal reflector whose level is within 0.25 m. A wall or a slope is sampled
  by the mirror composite, which only replaces pixels of roughness under 0.01 that reconstruct
  onto the plane (within 8 cm). A rough wall stays on screen-space reflections.
- The image is stored tonemapped, and the water inverts that tonemap only approximately, so bright
  highlights in the planar reflection are compressed.
- The near plane is replaced by the reflector (an oblique projection), which tilts the far plane
  too: in a view looking along the surface, very distant geometry near the horizon can be cut.
- The image is drawn at the main camera's time; it does not use temporal anti-aliasing, so thin
  geometry can shimmer in the reflection.

## Agents

`render.planar_reflections` reports the budget, the views drawn and each reflector's skip reason.
`render.planar_reflector_add` and `render.planar_reflectors` spawn and list the components.
`render.planar_reflection_debug` sets the mirror composite's debug view. See
[Planar reflections (agents)](../agents/planar-reflections.md).
