# Exporting a glTF binary to USDA (`regia export usda`)

`regia export usda` reads a glTF binary (`.glb`) and writes one USDA stage, with its texture files
beside it. The stage is an exchange file for a DCC tool. It is not a cooked Regia format: it has no
`format_version`, and `regia upgrade-project` does not migrate it.

This command is CLI only. It has no agent method. An agent that has a scene as data instead of a
`.glb` calls [`editor.usd_export`](usd-export.md), which writes a binary crate.

```text
regia export usda --glb prop.glb --out prop.usda
```

## What is written

The file starts with `#usda 1.0`. The default prim is `World`, an `Xform`. `metersPerUnit` is
`1` (a glTF file is in meters; a USDA file that omits the value is treated as centimeters) and
`upAxis` is `Y`.

| glTF | USDA | Notes |
|---|---|---|
| Default scene, or the first scene | Children of `World` | With no scene, the nodes that are not children of another node. |
| Node | `Xform` | Translation, orientation and scale, or one matrix when the node stores a matrix and is not animated. An identity transform is omitted. |
| Triangle primitive | `Mesh` | One prim per primitive. Points and indices stay in the glTF order. |
| `POSITION` | `point3f[] points` | |
| Indices, or `0, 1, 2, ...` when the primitive has none | `int[] faceVertexCounts` (all `3`) and `int[] faceVertexIndices` | |
| `NORMAL` | `normal3f[] normals` (`interpolation = "vertex"`) | Omitted when the primitive has no normals, or when the stream length is not the point count. Normals are not invented. |
| `TEXCOORD_0`, `TEXCOORD_1`, ... | `texCoord2f[] primvars:st`, `primvars:st1`, ... (`interpolation = "vertex"`) | The `t` coordinate is flipped. See [UV origin](#uv-origin). |
| Triangle winding | `orientation = "rightHanded"` | The same counter-clockwise order as the glTF primitive. |
| | `subdivisionScheme = "none"` | Without this, a mesh is treated as a subdivision surface. |
| Point bounds | `float3[] extent` | The axis-aligned bounds of that primitive's points. |
| Material | `Material` with a `UsdPreviewSurface` | In one scope below `World`. See [Materials and textures](#materials-and-textures). |
| Skin | `SkelRoot`, `Skeleton`, `SkelAnimation` | See [Skins, animation and blend shapes](#skins-animation-and-blend-shapes). |
| Morph target | `BlendShape` | |
| Animation | Time samples | |
| Camera, `KHR_lights_punctual` light | `Camera`, `SphereLight`, `DistantLight` | See [Cameras and lights](#cameras-and-lights). |

A node matrix is written as `matrix4d xformOp:transform`. glTF stores a column-major matrix, and
the translation is in the last column. The USDA matrix is the row-vector form, so the translation
is in the last row. A decomposed transform is `xformOp:translate`, `xformOp:orient` (a `quatf` in
`w, x, y, z` order) and `xformOp:scale`, and `xformOpOrder` lists those ops in that order: the
order the schema example uses, which is the opposite of the order the ops are applied, so the
scale is the most local and the result matches glTF's translate-rotate-scale.

Sibling names are USDA identifiers (`A-Z`, `a-z`, `_`, then digits). A character outside that set
becomes `_`. Two siblings do not share a name.

The same `.glb` and the same `--out` name give the same bytes on every run.

## UV origin

glTF `TEXCOORD_n` has its origin at the upper left of the image. A USD `st` set has its origin at
the lower left. This writer stores `1 - t`, so a texture is upright in a tool that follows the
preview-surface rule. Stages that earlier releases wrote hold `t` as the glTF file does: a tool setting
that flips `t` for those files must be turned off for a new export.

## Materials and textures

A material that a written mesh uses becomes one `UsdPreviewSurface` with
`useSpecularWorkflow = 0`. An input reads its texture when there is one, else it holds the constant.

| glTF | `UsdPreviewSurface` input | Texture `scale` and `bias` |
|---|---|---|
| Base color | `diffuseColor` | Scale: the base color factor. |
| Base color alpha | `opacity` | Only for alpha mode `BLEND` or `MASK`. |
| Alpha cutoff | `opacityThreshold` | Only for `MASK`, and only when it is above 0. |
| Metallic (blue), roughness (green) | `metallic`, `roughness` | Scale: the two factors. |
| Normal texture | `normal` | Scale `2s, 2s, 2`, bias `-s, -s, -1` for a normal scale of `s`. |
| Occlusion (red) | `occlusion` | Scale `s`, bias `1 - s` for a strength of `s`. |
| Emissive factor times `KHR_materials_emissive_strength` | `emissiveColor` | Scale: that product. |
| `KHR_materials_ior` | `ior` | Written when the material has the extension. |

Each texture is a `UsdUVTexture` that reads the UV set the glTF texture names. `sourceColorSpace` is
`sRGB` for base color and emission and `raw` for the rest. `wrapS` and `wrapT` come from the glTF
sampler. `doubleSided` goes on the mesh.

PNG and JPEG images inside the `.glb` are copied byte for byte into the folder of the stage. The
name is `<stage>.<image>.png` or `.jpg`: `prop.usda` with an image named `Bark` writes
`prop.Bark.png`. An image with no name is `image` and its number, a character other than a letter,
a digit or `-` becomes `_`, and a name already in use gets `_2`, `_3`, and so on. The stage refers to
the file as `@./prop.Bark.png@`, so move the stage and its textures together. A file of that name
from an earlier export is replaced.

## Skins, animation and blend shapes

A stage has one timeline. Time codes are seconds (`timeCodesPerSecond = 1`), from 0 to the last
key. The stage plays the first glTF animation. A file with no animation has no time codes.

- **Nodes.** An animated node keeps its rest value and gets time samples on `xformOp:translate`,
  `xformOp:orient` and `xformOp:scale`.
- **Skins.** Each skin a mesh uses becomes one `SkelRoot` directly below `World`, because glTF places
  a skinned mesh by its joints and ignores the transform of its node. The `Skeleton` holds the joint
  paths, `bindTransforms` (the inverse of the glTF inverse bind matrices) and `restTransforms`. The
  meshes hold `primvars:skel:jointIndices` and `primvars:skel:jointWeights` with four influences for
  each `JOINTS_n` set.
- **Joint animation.** A `SkelAnimation` holds translations, rotations and scales of all joints at
  every key of any joint. The joint nodes are also written as `Xform` prims.
- **Blend shapes.** Each morph target becomes a `BlendShape` with `offsets` and, when the target has
  them, `normalOffsets`. Its name comes from `extras.targetNames` of the glTF mesh. The weights are
  `blendShapeWeights` of the `SkelAnimation`. A mesh with morph targets and no skin gets a `SkelRoot`
  with one still joint below its node.
- **Later animations.** Each one that moves a skin or a blend shape is a `SkelAnimation` in that
  `SkelRoot`. To play it, point `skel:animationSource` at it. Its motion of other nodes is left out
  and named.

USD interpolates between samples linearly, and rotations along the arc. A glTF `STEP` channel gets
one more key just before each jump. A `CUBICSPLINE` channel is sampled 30 times for each second, plus
its own keys.

## Cameras and lights

| glTF | USDA | Conversion |
|---|---|---|
| Perspective camera | `verticalAperture`, `horizontalAperture`, `focalLength` | glTF has only the angle, so the film height is set to 24 mm (`0.24`, in tenths of a stage unit). The focal length is `0.24 / (2 tan(yfov / 2))`, and the width is the height times the aspect ratio. |
| Orthographic camera | The two apertures | `20 * xmag` and `20 * ymag`: the magnification is half the view, and an aperture is in tenths of a stage unit. |
| `znear`, `zfar` | `clippingRange` | In meters. |
| Point light, candela | `SphereLight`, `treatAsPoint = 1` | The same number. The radius is `0.5641896`, so the sphere shows 1 m² from every side and its luminance in nits equals its intensity in candela. |
| Spot light | The same, with `ShapingAPI` | `shaping:cone:angle` is the outer angle in degrees. `shaping:cone:softness` is `1 - inner / outer`. |
| Directional light, lux | `DistantLight`, `angle = 0` | The same number. |
| Color | `inputs:color` | Linear, unchanged. |

A tool that ignores `treatAsPoint` shows the point or spot light as a sphere of that radius.

## What is not written

Everything the stage cannot hold is named, one line for each thing. The command prints the lines as
`not copied: ...`, and the stage holds the same lines as `notCopied` in its `customLayerData`:

```text
not copied: material "Glass": extension KHR_materials_transmission is not written
not copied: mesh "Rope" primitive 0: not written: drawing mode Lines is not a triangle list
```

The lines name:

- primitives that are not triangle lists, and primitives with no triangles;
- vertex attributes with no place in the stage: tangents, vertex colors and custom attributes;
- every glTF extension except `KHR_lights_punctual`, `KHR_materials_ior` and
  `KHR_materials_emissive_strength` (`KHR_texture_transform`, clearcoat, transmission and unlit
  materials are examples), and the number of objects with `extras`;
- images that are outside the `.glb`, or are neither PNG nor JPEG: the materials keep their constant
  values;
- nearest filtering, and the range of a light;
- scenes other than the written one, and meshes, materials, images, skins, cameras and lights that
  nothing in the written scene uses;
- the node motion of every animation after the first;
- values that are replaced or approximate: a camera with no aspect ratio (written 3 wide by 2 high)
  or no far plane (written as 1000000), cubic splines, a joint pose that would need a shear, and a
  joint whose inverse bind matrix has no inverse.

A file whose triangles all come out empty (no mesh, only lines or points, or positions with no
triangles) is `usda_empty`. There is no USDA reader in this command.

## Errors

The process prints `error: <code>: <detail>` and exits 1. A successful run prints the path, the
byte count, the node count and the mesh count, then the path of each texture, then what was not
copied, and exits 0. The stage and its textures are written to temporary files in the destination
folder and then renamed into place, the stage last. After a failed write every destination holds
what it held before, and no temporary file stays. `usda_empty` does not create the destination and
does not replace a file that is already there.

| Code | Meaning |
|---|---|
| `usda_glb_missing` | The `.glb` path does not exist. |
| `usda_glb_invalid` | The file is not a glTF 2 binary, it does not parse, a number is not finite, an index is outside the primitive's points or does not fit in a USDA `int`, a triangle index count is not a multiple of 3, a joint number is outside its skin, a camera or spot light has unusable values, the node hierarchy has a cycle, or a node has two parents. |
| `usda_empty` | The file has no triangle mesh to write. Nothing is written. |
| `usda_write` | The stage or a texture could not be written or renamed. |

## Checking the file

Open the `.usda` in a DCC tool, or read it back with the engine:
[`editor.usd_import_report`](usd-export.md) lists the meshes, materials, skeletons and skins of a
stage. That reader does not read blend shapes, or the rotation and scale samples of joints.
