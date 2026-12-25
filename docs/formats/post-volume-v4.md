# `PostVolume` component, format version 4

A post volume stored inside `.level.ron` / `.prefab.ron` files like any reflected component
(`regia_render::post_volumes::PostVolume`, a pinned type path). Design and blending rules:
[`docs/specs/30-post-volumes-and-physical-camera.md`](../specs/30-post-volumes-and-physical-camera.md)
(ADR-1464; this version ADR-15276 and ADR-16927). Version 3 is described in
[`post-volume-v3.md`](post-volume-v3.md); version 4 adds two things and changes nothing else.

```ron
"regia_render::post_volumes::PostVolume": (
    format_version: 4,
    enabled: true,
    shape: Sphere(radius: 6.0),
    priority: 2,
    blend_distance: 1.5,
    weight: 1.0,
    overrides: (
        tonemap: Some(None),
        curve_shadows: Some(12.0),
        vibrance: Some(15.0),
        local_tone: Some(true),
    ),
    lut: None,
),
```

| Addition | Values | Default | Notes |
|---|---|---|---|
| photographic overrides in `overrides` (ADR-15276) | see spec 30 § 10.5 | unset | Parametric tone amounts and splits, four point curves, the 8-band mixer, vibrance, three wheels, whites, blacks, local highlights and shadows, clarity, and the `local_tone` switch. An unset field is the identity grade. |
| `overrides.tonemap` value `None` (ADR-16927) | `Some(AgX)`, `Some(AcesFitted)`, `Some(Neutral)`, `Some(None)` | unset | `Some(None)` selects the identity tone curve: the exposed color is clamped to `0..=1` and encoded, with no highlight roll-off and no default look. A plain `None` still means that the volume leaves the tone curve alone. |

Every other field is unchanged from version 3.

**Versioning** (`docs/specs/12-assets.md` § 4a): versions 0 to 3 are read as 4 by `PostVolume::migrate`
(`post_volume_migration_sources()` is `[0, 1, 2, 3]`). An older component has none of the new fields and one of the
three older tone curves, so it reads with no value changed. The two additions share version 4 because both reach their
first release together, and a release moves a format at most one version step (ADR-7724). A version above the engine's
`POST_VOLUME_FORMAT_VERSION` is skipped by the renderer with one warning, and `render.set_post_volume` refuses to edit
it (`newer_format`). The reflected field list and the enum values are hashed by `cargo xtask check-formats` (entry
`post-volume`). The frozen corpus holds `post-volume/v4.ron` (the photographic overrides) and
`post-volume/v4-tonemap-none.ron` (the identity tone curve).
