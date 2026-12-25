# `.tune.ron` v1

Registry name `tune`. In-file magic `regia-tune`. Extension `.tune.ron`. ADR-16389, spec 146.

A file stores the shipped dial values and the game and user presets. It does not store dial specs. The game registers specs in code. A value whose id is not registered is `tune_unknown_id`.

## Shape

```
(
    format: "regia-tune",
    version: 1,
    dials: [
        (id: "a.b", value: 1.5),
    ],
    presets: [
        (
            name: "arcade",
            kind: "game",
            note: "snappier",
            values: [
                (id: "a.b", value: 2),
            ],
        ),
    ],
)
```

`kind` is `game` or `user`. The baseline preset is not stored. A value is a bool, an integer, or a finite float written with Rust `Display`. A choice is its index. A bool is `true` or `false`.

## Rules

- Indent 4, trailing commas, one trailing newline.
- Dials are sorted by id. Presets are sorted by kind (`game` before `user`) then by name.
- Ids are 1 to 128 bytes of ASCII letters, digits, `_` and `.`.
- A note is at most 512 bytes. A preset name is 1 to 64 bytes and is not `Shipped baseline`.
- At most 4096 dials and 256 presets. The file is at most 1 MiB.
- Unknown fields, comments, and a second version are `tune_format`.
- Numbers are locale-independent. `10.0` is rewritten as `10`. An integer token that does not fit in `i64` is a finite `f32` (that is how Rust prints a large float). The canonical text round-trips byte for byte.
- A patch (`export_patch`) is the same shape and may contain only the dials that differ from shipped, plus user presets. A `game` preset in a patch is `tune_format`.

`save_as_shipped` writes the full snapshot atomically and leaves `path.bak` when the path already existed. The path is the caller's. When `allow_save_as_shipped` is off, that call returns `tune_shipped_pinned` and writes nothing; `export_patch_to` still writes the patch to the path the caller passes.

There is no older version. `regia upgrade-project` accepts v1 and refuses anything else.
