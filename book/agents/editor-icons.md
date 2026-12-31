# Editor line icons (agents)

ADR-16115. Code: `regia_style::icons` (the SVGs) and `regia_style::icon_image`
(drawing); `regia_editor::icons` and `regia_editor::controls` put them on the editor's buttons in the active theme.
An app uses the same icons without the editor: [Style crate (agents)](style-crate.md).

The editor's toolbar, menu and list icons are line drawings in one style: an SVG on a 24 × 24 grid, a 1.5-unit
stroke with round caps and joins in the current color, and no fill of its own. There are two sources:

- **The house set** (`origin: "house"`): the brand's 80 interface icons (arrows, chevrons, folder, file, search,
  sort, settings, play, stop, trash, warn and the rest), copied unmodified into
  `crates/regia_style/assets/icons/house`. `crates/regia_style/assets/icons/README.md` lists each file with its
  sha256.
- **Editor additions** (`origin: "editor"`): icons the house set lacks, drawn in the same style under
  `crates/regia_style/assets/icons/editor`: the scene node kinds (`mesh`, `light`, `audio`, `physics-body`,
  `collider`, `particle`, `script`, `scene`, `prefab`; cameras use the house `camera`), the transform tools
  (`select`, `move`, `rotate`, `scale`, `snap`, `local`, `global`), play-mode `step` (play and stop come from the house set),
  the project actions (`project`, `import`, `scan`), favorites (`star`, `star-filled`) and the `warning-badge` row
  badge.

This set is separate from the asset-kind color icons of [Editor icon set (agents)](editor-icon-set.md), which stay
in the Outliner and Content Browser.

## Drawing

`icons::icon(ui, Icon, size)` draws an icon at `size` points in the current text color; `icons::icon_tinted` takes
the color. The editor rasterizes the SVG with resvg at the drawn size in physical pixels (points times
`pixels_per_point`), with the current color replaced by the tint, and caches the texture per icon, pixel size and
color. An icon is therefore drawn once per size and color, and is sharp at every `appearance.ui_scale` and display
density.

`icons::icon_button(ui, ButtonKind, Icon, label)` adds an icon and label button, and `icons::icon_only_button` an
icon button with a tooltip (which is also its accessible name). Button icons are rasterized white and tinted by
egui with the button's text color, so they follow the hover and disabled colors. The button kinds come from
`controls::ButtonKind`:

| Kind | Fill | Label |
|---|---|---|
| `primary` | Signal | `on_signal` |
| `secondary` | the theme's idle control fill | the button text color |
| `ghost` | none until hovered | the button text color |
| `danger` | the idle control fill, with an error-colored outline | `accents.error_text` |

Every kind keeps 4.5:1 contrast between its label and its fill in every built-in theme (a unit test checks it).
Dialogs show errors and warnings with `controls::banner`: a panel-tinted frame with an outline and icon in the
kind's color and the message in the theme's text color.

## `editor.icons`

Read-only, no parameters, no errors. Lists every icon.

```json
{ "count": 103, "house": 80, "editor": 23, "grid": 24, "stroke_width": 1.5,
  "icons": [ { "name": "arrow-down", "origin": "house", "path": "crates/regia_style/assets/icons/house/arrow-down.svg" } ] }
```

- `name`: the SVG file name without `.svg`, the same as the `Icon` variant in kebab case.
- `origin`: `house` or `editor`.
- `path`: the SVG in the repository.

The icons are listed house set first, each group by name.

```text
editor.icons
```
