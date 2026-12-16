# `.matparams.ron` (v1)

Project-wide shared material parameter set (`regia_matgraph::param_set`, ADR-14432). Materials
declare a named set in `MaterialGraph::shared_param_sets` and read individual values with
`Node::SharedParam { set, name, ty }`.

## Schema (`MATPARAMS_FORMAT_VERSION = 1`)

| Field | Type | Meaning |
|---|---|---|
| `format_version` | `u32` | `1`. A newer version is refused before the body is read (`ParamSetError::NewerVersion`). |
| `name` | `String` | Display name of the parameter set. |
| `description` | `String` (optional) | Short description shown in the editor; omitted when empty. |
| `params` | `Vec<SharedParamDecl>` | Up to `MAX_SHARED_PARAMS` (64) uniquely named parameters. |

Each `SharedParamDecl` has:

| Field | Type | Meaning |
|---|---|---|
| `name` | `String` | Non-empty identifier (`[A-Za-z0-9_]`, max 64 chars), unique within the set. |
| `value` | `ParamValue` | Default value (`Float`, `Vec2`, `Vec3`, `Vec4`, or `Color([r, g, b])`). All components must be finite. |
| `category` | `String` (optional) | Editor inspector group label; omitted when empty. |
| `tooltip` | `String` (optional) | Editor inspector tooltip; omitted when empty. |
| `range` | `Option<ParamRange>` (optional) | Optional `(min, max, step)` bounds checked against `value`; omitted when `None`. |

Unknown fields are errors (`#[serde(deny_unknown_fields)]`).

## Example

```ron
(
    format_version: 1,
    name: "weather_globals",
    description: "Shared weather and ambient shading parameters.",
    params: [
        (
            name: "rain_wetness",
            value: Float(0.35),
            category: "Weather",
            tooltip: "Global surface wetness factor.",
            range: Some((min: 0.0, max: 1.0, step: 0.05)),
        ),
        (
            name: "ambient_tint",
            value: Color((0.85, 0.9, 1.0)),
            category: "Lighting",
        ),
    ],
)
```
