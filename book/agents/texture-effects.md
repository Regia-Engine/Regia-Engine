# Texture packs and effects as files

Write a channel pack or the result of texture effects to a PNG in the project (ADR-16020). The work
runs on the GPU when the machine has a hardware adapter and on the CPU otherwise; the file is the
same on both, byte for byte. Two editor methods and two CLI commands do the same work.

Use them to hand an ORM map to another tool, to turn a gloss map into a roughness map, or to bake
several variants of one source. A texture that only the game needs does not need a file: name the
`.texpack.ron` in the material and the cook packs it
([channel-pack recipes](texture-coverage.md#channel-pack-recipes)).

## `asset.texture_pack_export`

```json,ignore
{ "method": "asset.texture_pack_export",
  "params": { "path": "assets/rocks/rock_orm.texpack.ron", "out": "export/rock_orm.png" } }
```

Packs the recipe and writes the RGBA8 result. Params: `path` and `out` (required, project-relative;
`out` ends in `.png`), `backend`, `overwrite`.

The answer: `{ path, out, width, height, backend, fallback }`. `backend` is where the channels were
packed (`gpu` or `cpu`). `fallback` says why work that could have used the GPU ran on the CPU, or is
`null`.

## `asset.texture_effects`

```json,ignore
{ "method": "asset.texture_effects",
  "params": { "path": "assets/rocks/rock_gloss.png",
              "outputs": [
                { "out": "export/rock_rough.png", "effects": [{ "effect": "invert" }] },
                { "out": "export/rock_soft.png",
                  "effects": [{ "effect": "invert" }, { "effect": "box_blur", "radius": 4, "wrap": true }] }
              ] } }
```

Runs each output's effects, in order, on one source image (PNG, JPEG, TGA or BMP) and writes each
result as a PNG of the source's size. No file is written unless every output was computed.

| Param | Meaning |
|---|---|
| `path` | The source image, project-relative. |
| `outputs` | 1 to 16 of `{ out, effects, encoding? }`. An empty `effects` converts the encoding only. |
| `encoding` | How the source stores red, green and blue: `linear` (default; roughness, height, masks) or `srgb` (base color). An output's own `encoding` defaults to this one. |
| `backend` | `auto` (default), `cpu` or `gpu`. `auto` uses the CPU when the adapter is a software one; `gpu` is an error when the GPU cannot run the work. |
| `overwrite` | Replace output files that exist. Default `false`. |

The effects:

| Effect | Fields |
|---|---|
| `invert` | `channels` (default `"rgb"`): stores `1 - value`. |
| `levels` | `in_black`, `in_white`, `out_black`, `out_white` (0 to 1; defaults 0, 1, 0, 1), `channels` (default `"rgb"`): a linear remap. |
| `channels` | `r`, `g`, `b`, `a`: each an input channel (`"r"`, `"g"`, `"b"`, `"a"`, `"luma"`) or a number from 0 to 1. A channel left out keeps its value. |
| `box_blur` | `radius` in texels (required), `wrap` (default `false`; `true` reads across the opposite edge, for a tiling texture). |

Effects work on linear values at 16 bits per channel, so a chain does not round to 8 bits between
steps. `channels` strings name the channels to change, such as `"g"` or `"rgba"`.

The answer: `{ path, width, height, files: [{ out, backend }], transfers, fallback }`. `transfers`
counts what moved to and from the GPU:

- `uploads` is 1 for a source however many outputs use it; `uploads_shared` counts the other uses.
- `readbacks` is one per output file. A chain of effects adds none: its steps stay on the GPU.
- `dispatches`, `upload_bytes` and `readback_bytes` size the work. All are 0 on the CPU.

## Rules

Both methods need the `assets` permission, are refused for a read-only client, and are not undo
steps. They run on the editor thread, so an image above 4096 × 4096 texels is refused
(`texture_too_large`); the CLI has no such limit.

Errors carry `data.reason`:

| Reason | When |
|---|---|
| `texture_params` | A missing, unknown or mistyped param, an unknown effect, or a number of outputs outside 1 to 16. |
| `texture_output_exists` | An output file exists and `overwrite` is not `true`. |
| `texture_too_large` | The source or the packed image is above 4096 × 4096 texels. |
| `texture_gpu_bad_effect` | An effect's value is out of range, or a chain is too long. |
| `texture_gpu_bad_output` | An output is not a `.png`, is named twice, or is one of the files it is made from. |
| `texture_gpu_no_adapter` | `backend: gpu` in an editor without a GPU device. |
| `texture_gpu_limit` | `backend: gpu` and the image does not fit the adapter's limits. |
| `texture_gpu_device` | `backend: gpu` and the device failed during the work. |
| `texture_gpu_write` | The file cannot be written. |
| `locked_by_other` | Another user holds the lock of an output file. |
| `texpack_*` | The recipe or a source fails; the codes are on [the format page](../../docs/formats/texpack-ron.md). |
| `path_outside_project` | A path leaves the project. |

## From the command line

```sh
regia assets texture-pack assets/rocks/rock_orm.texpack.ron --out export/rock_orm.png
regia assets texture-effects assets/rocks/rock_gloss.png \
  --output 'export/rock_rough.png=[{"effect":"invert"}]' \
  --output 'export/rock_soft.png=[{"effect":"invert"},{"effect":"box_blur","radius":4}]' --json
```

`--backend auto|cpu|gpu` chooses where the work runs, `--encoding linear|srgb` sets how the source
and the outputs of `texture-effects` store their values, and `--json` prints the same report as the
methods. The commands replace an existing output file.

## From Rust

`regia_asset_pipeline::texture_gpu::TextureProcessor` is the same work without files: `apply` runs a
chain on a `SourceImage` and returns a `WorkingImage` that stays where it was made,
`continue_chain` adds effects to it, `pack` and `pack_orm` gather channels of several, and `read`
brings the result back. Effects that share one `Arc<SourceImage>` share its upload.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

Host methods outside the runtime schema (the `agent-examples` check does not read this block):

```text
asset.texture_effects {"path": "<path>", "outputs": [{"out": "<file.png>", "effects": [{"effect": "invert"}]}]}
asset.texture_pack_export {"path": "<path>", "out": "<file.png>"}
```
