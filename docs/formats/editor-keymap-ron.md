# `editor_keymap.ron` (editor shortcuts, v2)

Spec: `docs/specs/19-editor.md` § 2 (Keymap), ADR-2321, ADR-16754. Per user: `<user config>/regia/editor_keymap.ron`; `editor.keymap_export` writes the same shape anywhere. Registered in `cargo xtask check-formats` and `regia upgrade-project` as `editor-keymap` (ADR-7902; the shape is guarded through `regia_core::editor_formats`, kept equal to the editor's types by `regia_editor`'s `user_formats` tests). Fuzz target `editor.keymap` (`regia_editor::baseline_fuzz`); corpus fixture `crates/regia_agent/tests/fixtures/format-corpus/editor-keymap/` (loaded by `crates/regia_editor/tests/format_corpus.rs`).

```ron
(
    format_version: 2,                          // 1 is read too, see below
    bindings: {                                 // optional; command id → chord
        "view.toggle_grid": "Ctrl+G",
        "layout.reset": "Ctrl+Alt+Shift+R",
    },
    mouse: {                                    // optional, since version 2; command id → mouse shortcut
        "view.frame_selection": "MouseMiddle",
        "view.toggle_grid": "Ctrl+MouseBack",
    },
)
```

- A key of `bindings` or `mouse` may start with a scope and a colon (`"viewport:view.toggle_grid"`).
- A mouse shortcut is an alternative beside the command's key, never instead of it. Its value is `Ctrl`, `Alt` and
  `Shift` in any combination, then `MouseMiddle`, `MouseBack` or `MouseForward`. Any other button, and a mouse shortcut
  on a command whose key is held rather than pressed, is dropped with a diagnostic (`bad_mouse`, `held_command`).
- Key names are the names of a US keyboard on every layout.
- A binding in the file wins over a built-in shortcut with the same chord, and it is kept when it equals the command's
  own default, so a later change of that default does not move it.
- Version 1 has no `mouse` map. It loads with an empty one, and the editor writes version 2 on its next save.
  `regia upgrade-project` rewrites the version number only (`editor_keymap::keymap_migration_sources` is `[1]`).
- Bindings of command ids this build does not know are kept for write-back, in both maps.
- A file with a newer `format_version` is refused and left untouched (the editor never overwrites it); `regia upgrade-project` reports its version and leaves it alone.
