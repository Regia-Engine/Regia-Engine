# `.matlayer.ron` (v1)

Reusable material layer asset (`regia_matgraph::layer`, ADR-14432). A `.matgraph.ron` material
stacks layers via `MaterialGraph::layers` (`MaterialLayerSlot`), optionally driven by a graph
node blend mask (`mask_node`) and scalar `weight`.

## Schema (`MATLAYER_FORMAT_VERSION = 1`)

| Field | Type | Meaning |
|---|---|---|
| `format_version` | `u32` | `1`. A newer version is refused before the body is read (`LayerError::NewerVersion`). |
| `name` | `String` | Display name of the layer. |
| `category` | `String` (optional) | Library category shown in the editor; omitted when empty. |
| `description` | `String` (optional) | Short description; omitted when empty. |
| `params` | `Vec<ParamDecl>` (optional) | Parameters exposed to slots instantiating this layer. |
| `textures` | `Vec<TextureDecl>` (optional) | Textures sampled by this layer. |
| `switches` | `Vec<SwitchDecl>` (optional) | Static switches of this layer. |
| `functions` | `BTreeMap<String, FunctionSource>` (optional) | Material functions used inside this layer; omitted when empty. |
| `nodes` | `BTreeMap<String, Node>` | Node graph producing the layer's surface outputs. |
| `output` | `SurfaceOutputs` | Surface outputs produced by this layer. |

Unknown fields are errors (`#[serde(deny_unknown_fields)]`).

## Example

```ron
(
    format_version: 1,
    name: "moss_layer",
    category: "Organic",
    description: "Reusable damp moss surface layer.",
    params: [
        (name: "roughness", value: Float(0.8)),
    ],
    nodes: {
        "green": Vec3((0.12, 0.34, 0.1)),
        "rough": Param("roughness"),
    },
    output: (
        base_color: Some("green"),
        roughness: Some("rough"),
    ),
)
```
