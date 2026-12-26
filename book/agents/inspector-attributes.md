# Inspector attributes

Add these attributes to reflected Rust types with `#[reflect(@…)]`.

| Attribute | Where it goes | Meaning |
|---|---|---|
| `@Advanced` | Named field of a reflected struct | Places the field in the **Advanced fields** disclosure for its category. |
| `@EditorStatus::Experimental` or `@EditorStatus::Deprecated` | Reflected component type or field | Describes the lifecycle status for Inspector badges. |
| `@VectorHandle` | Reflected `Vec3` field | Marks a vector as a candidate for a viewport handle. |

```rust
use regia_core::math::Vec3;
use regia_ecs::attrs::{Advanced, Category, EditorStatus, VectorHandle};
use regia_ecs::prelude::*;

#[derive(Component, Reflect, Default)]
#[reflect(Component, Default, @EditorStatus::Experimental)]
struct Launcher {
    #[reflect(@Category("Placement"), @VectorHandle)]
    spawn_offset: Vec3,
    #[reflect(@Category("Placement"), @Advanced, @EditorStatus::Deprecated)]
    alignment_bias: f32,
}
```

The Inspector keeps one disclosure per category, with a separate disclosure for uncategorized fields.
Tab to the disclosure and press Enter to toggle it. Property search and **Modified only** reveal
matching fields without changing the disclosure. A field pinned to the top remains accessible there.
Use **Preferences → Inspector → Always show advanced fields** to show them inline.

`@EditorStatus` and `@VectorHandle` drive the Inspector lifecycle banners/tags (in both single- and
multi-selection), API Reference badges, and Viewport vector-field grab handles
([Handles and snap targets](handles.md#editorvector_handles)). Read all three through `EditorAttrs`
in Rust. In `types.describe { type }`, the component status is `attrs.editor_status`. Field schemas
carry `x-advanced`, `x-editor-status`, and `x-vector-handle` when those attributes are present. Status
values are `experimental` and `deprecated`.

## Status banners and the manual button

A component type marked `@EditorStatus` draws a framed banner at the top of its expanded section:
"<Component> is experimental: its fields and behavior may change." in the theme's warning color, or
"<Component> is deprecated: it will be removed; see its manual page for the replacement." in its
error color. A marked field draws a short `experimental` or `deprecated` tag beside its label; a
screen reader hears "<field> is deprecated". Both are view-only: nothing goes on the undo stack.

Every component section has a **? Manual** button in its tools row (also **Open the manual for
<Component>** in the header's context menu). It opens the manual page whose heading names the
component, scrolled to that section, the way F1 over one of its fields does; a component with no
section opens the Inspector page. Tab reaches the button and Enter activates it; its accessible name
is "Open the manual for <Component>". The agent route is
`editor.help_context { panel: "inspector", field: { component }, open: true }`
([Editor preferences](editor-preferences.md) documents its answer and errors).

## Agent access

Use `editor.inspect_selection { entities?, search?, modified_only?, raw?, show_advanced? }`.
Omit `entities` to use the editor selection. `show_advanced` overrides the preference for this
request. `search`, `modified_only`, and `raw` can reveal advanced rows independently. Returned
rows under an advanced field carry `advanced: true` and `advanced_category` if the field has
`@Category`. Advanced rows marked `@Hidden` require `raw: true`. A component whose type is marked
`@EditorStatus` carries `status: "experimental"` or `status: "deprecated"`, and so does a field row
marked with it.

```json
{"method":"editor.inspect_selection","params":{"show_advanced":true}}
```

Read or change the per-user setting with `editor.prefs_get`, `editor.prefs_set`, and
`editor.prefs_reset`. The key is `inspector.show_advanced` and defaults to `false`.

```json
{"method":"editor.prefs_set","params":{"values":{"inspector.show_advanced":true}}}
```

An invalid `show_advanced` value returns the existing invalid-params error (`F0002`). Disclosure and
preference changes leave the undo stack alone. `editor.set_property` edits the revealed field
through the usual undoable command.
