# Object motion blur

`ObjectMotionBlur` on an entity limits how much that entity blurs while the camera's motion blur
keeps blurring everything else: a hero car stays sharp against a streaking road, and its wheels can
keep the blur of their own spin (ADR-16999).

There is no method of its own. The component is read and written with the entity component methods,
saved with the scene, and keyed by tracks.

## Fields

| Field | Values | Meaning |
|---|---|---|
| `scale` | 0 to 1, default 1 | How much of the motion in `scope` blurs. 0 is sharp, 1 is the same as no component. |
| `scope` | `WholeMotion` (default), `OwnMotion` | `WholeMotion` scales all motion on screen, the camera's part included. `OwnMotion` scales only what the object moves by itself; the blur of a camera move stays. |
| `keep_spin` | 0 to 1, default 0 | How much the entity's own spin (its rotation relative to its parent) blurs, when that is more than `scale`. For wheels and rotors. |

Values outside 0 to 1 are clamped when the frame is drawn. A non-finite `scale` reads as 1 and a
non-finite `keep_spin` as 0.

The limit covers every mesh below the entity, down to the next entity with an `ObjectMotionBlur` of
its own. A default component on a child gives that child full blur again.

## When it shows

The component changes pixels only where the view has motion blur: a `PhysicalCamera` with motion
blur, a render profile that allows it, and temporal antialiasing on. If nothing changes, check those
first.

- Alpha-blended meshes write no motion. They blur with what is behind them.
- A view model uses `scale` on its whole motion. `scope` and `keep_spin` have no effect on it.
- One frame holds 128 different limits; objects with equal limits share one. Past that an object
  first loses `keep_spin`, then blurs in full, and the log has one warning.

## Examples

Keep an entity sharp:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "scene.add_component",
  "params": {
    "entity": 4294967297,
    "component": "ObjectMotionBlur",
    "value": { "scale": 0.0, "scope": "WholeMotion", "keep_spin": 0.0 }
  }
}
```

Let its wheel keep the blur of its turning:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "scene.add_component",
  "params": {
    "entity": 4294967298,
    "component": "ObjectMotionBlur",
    "value": { "scale": 0.0, "scope": "WholeMotion", "keep_spin": 1.0 }
  }
}
```

Change one field:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "scene.set_property",
  "params": {
    "entity": 4294967297,
    "component": "ObjectMotionBlur",
    "path": "scale",
    "value": 0.5
  }
}
```

`scene.get_entity` returns the fields under `components.ObjectMotionBlur.value`.
`scene.remove_component` takes the limit off.

## Keying it

A sequence property track with `property: "reflect:ObjectMotionBlur.scale"` eases the limit of the
bound entity over a shot. `reflect:ObjectMotionBlur.keep_spin` works the same way.
