# `render_layers.ron` (named render layers, v1)

Spec: the UI parity addendum (P-132), ADR-13580. The project's render layer names are in `config/render_layers.ron`.
The Inspector's bit-layer grid of a render mask (`@LayerMask("render")`: `Camera::layer_mask`, `LightLayers::mask`)
labels its cells with these names. Registered in `cargo xtask check-formats` and `regia upgrade-project` as
`render-layers` (the shape is guarded through `regia_core::editor_formats`, kept equal to the editor's types by
`regia_editor`'s `user_formats` tests). Fuzz target `editor.render_layers` (`regia_editor::baseline_fuzz`); corpus
fixture `crates/regia_agent/tests/fixtures/format-corpus/render-layers/` (loaded by
`crates/regia_editor/tests/format_corpus.rs`).

```ron
(
    format_version: 1,                  // must be 1
    layers: [                           // optional; written in bit order
        (bit: 0, name: "World"),        // bit 0 to 31; name 1 to 32 characters, no surrounding spaces
        (bit: 3, name: "Interior"),
    ],
)
```

- An unnamed bit shows as `Layer <bit>`. Names are labels only: scenes store masks as numbers, so renaming a layer
  changes no scene.
- A row with a bit past 31, an invalid name, or a bit or name an earlier row already has is not shown. It is kept
  and written back after the shown rows, so a file from a tool that allows more layers is not truncated.
- A file with a newer `format_version` is read for nothing and never written (editing answers
  `render_layers_read_only`); `regia upgrade-project` reports its version and never rewrites it.
