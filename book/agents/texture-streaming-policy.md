# Texture streaming before the first draw

Use `render.set_texture_streaming_policy` during loading to change how much of each
standard material's textures will be resident on first use. The runtime publishes the
active profile at the next scene extract, including an extract with no camera or window.
`render.get_texture_streaming_policy` reads the requested values immediately.

```json
{"jsonrpc":"2.0","id":1,"method":"render.set_texture_streaming_policy","params":{"eager":true,"budget_mib":512,"max_px":2048}}
```

```json
{"jsonrpc":"2.0","id":2,"method":"render.get_texture_streaming_policy","params":{}}
```

Both calls return the four requested fields and an `effective` object with the same four
fields from the runtime renderer. Before extraction, `effective` still describes the
previous publication. It is `null` without a renderer. For example, after extraction on a
device that keeps the requested budget, the result is

```json
{"jsonrpc":"2.0","id":2,"result":{"enabled":true,"eager":true,"budget_mib":512,"max_px":2048,"effective":{"enabled":true,"eager":true,"budget_mib":512,"max_px":2048}}}
```

| Field | Meaning |
|---|---|
| `enabled` | Enable streaming for standard materials. When false, first use uploads all levels. |
| `eager` | When true, first use uploads up to the edge cap as the resident budget permits. When false it starts with low mips. |
| `budget_mib` | Resident texture budget in MiB, an unsigned 32-bit integer. Zero allows unlimited residency. |
| `max_px` | Maximum resident edge in texels, an unsigned 32-bit integer. Zero uses the authored size. |

Supply at least one field. Omitted fields keep their values. Policy changes apply to the active
profile in memory. Selecting another profile loads its policy. Adapter memory limits and memory
pressure can reduce eager residency or adjust the effective budget. After extraction,
`render.memory_pressure` reports `stream.budget_bytes` for a host with a runtime renderer.

Before a host inserts `RenderSettings`, the getter reads the runtime default and the first edit
initializes that profile. An invalid field, value, or empty edit returns `F0002`. Reading
requires `read`, setting requires `edit_scene`, and a read-only session can only query
(`F0012` on an edit). MCP clients can call `render_get_texture_streaming_policy` and
`render_set_texture_streaming_policy`.

For synchronous Rust preloads, see [Rendering](../user-guide/rendering.md#publishing-the-texture-policy-before-a-draw).
