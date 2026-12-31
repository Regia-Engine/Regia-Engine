# Render layer names (editor)

ADR-13580. Code: `regia_editor::render_layers`; the file is `config/render_layers.ron` (format `render-layers` v1,
format page `docs/formats/render-layers-ron.md`).

A render mask is a 32-bit field where bit `n` is render layer `n`: a camera's `layer_mask` says which layers it draws
and a point or spot light's `LightLayers::mask` says which layers it lights (see [Render lights](render-lights.md)).
The Inspector draws such a field (`@LayerMask("render")`) as the bit-layer grid. The project can name the bits in
**Edit ▸ Project settings… ▸ Render layers (config/render_layers.ron)**: one text box per bit, committed when the box
loses focus. The grid then shows `Interior` instead of `Layer 3`. Unnamed bits show as `Layer <bit>`.

Names are labels only. Scenes store masks as numbers, so a rename changes no scene, and a rename is not an undo
step (rename back to undo). The file is created on the first name and rewritten in canonical RON (comments are lost).
The editor reads the file again when its contents change, so a hand edit or a revision-control update shows on the next
frame, also when it kept the modification time.

## `editor.render_layers_get`

```json
{}
→ { "path": "config/render_layers.ron", "exists": true, "count": 32,
    "layers": [ { "bit": 0, "name": "World", "named": true },
                { "bit": 1, "name": "Layer 1", "named": false }, … ],
    "kept": 0 }
```

`layers` always has 32 entries in bit order. `kept` counts rows the file holds but does not show (a bit past 31, an
invalid name, a repeated bit or name); they are written back unchanged. `error` is present when the file is not used:
it is from a newer editor or does not parse. The names are then all `Layer <bit>`.

## `editor.render_layers_edit`

```json
{ "edits": [ { "bit": 3, "name": "Interior" }, { "bit": 7, "name": "" } ] }
→ the editor.render_layers_get result after the edits
```

Each edit names a bit (1 to 32 characters, no surrounding spaces, unique among the named bits) or unnames it (an
empty `name`). Edits apply in order, all or nothing: one bad edit writes nothing.

| Error code | When |
|---|---|
| `render_layers_bad_edit` | `edits` is missing or not an array; a bit past 31; an invalid name; a name another bit has |
| `render_layers_read_only` | the file is from a newer editor (it is never rewritten) |
| `render_layers_parse` | the file does not parse |
| `render_layers_io` | the file cannot be read or written |
| `no_project` | no project is open |

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.render_layers_edit {"edits": []}
editor.render_layers_get
```
