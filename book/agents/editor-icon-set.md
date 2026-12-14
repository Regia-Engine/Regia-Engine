# Editor icon set (agents)

ADR-13114. Code: `regia_editor::{icon_set, icon_colors, kind_icons}`.

The editor's asset-kind and object icons are one set of vector icons. Each icon is a few lines, outlines and
fills on a 16 × 16 grid, scaled to the rect it is drawn in, so it is equally sharp at every `appearance.ui_scale`
(no bitmaps are involved).

## Color families

Every icon belongs to one color family, by domain:

| Family | Used for | Dark-theme color | Light-theme color |
|---|---|---|---|
| `neutral` | generic and gameplay markers (kind, star, gear, flag, key, coin, file) | the theme's text color | the theme's text color |
| `2d` | textures, video | `#7aa2f7` | `#2f5fd0` |
| `3d` | meshes, prefabs, lights, cameras, volumes, levels, world objects, effects | `#f28b82` | `#c0392b` |
| `ui` | UI layouts and animations, the Asset Viewer | `#81d98a` | `#23853a` |
| `audio` | sounds, sound cues, audio patches | `#f2c94c` | `#8f6a00` |
| `data` | data assets and tables, curves, materials, logic and AI graphs, trees | `#5fd4c8` | `#0e7c72` |
| `animation` | animation graphs, montages, sequences, shot lists, rigs, motion databases | `#c792ea` | `#8a3fc4` |

A color resolves in this order:

1. The family's dark-theme color.
2. On a light theme (the panel's luminance is 0.5 or more, as for Paper and `regia-light`), its light partner.
3. The `appearance.icon_saturation` preference: 0 is gray, 1 the color as designed, 2 twice as vivid.
4. The readability floor: when the result has less than 3:1 contrast against the panel (the WCAG non-text
   contrast minimum), it is mixed toward the theme's text color in tenths until it has. This keeps custom and
   bridged UI themes readable as well as the built-in ones.

Icons drawn over the viewport (`surface: "viewport"`) keep the dark-theme colors and skip step 4, since the
viewport stays dark under every theme.

## Mappings

- The Outliner's kind and role icon names (`kind_icons::ICONS`) map to the set through `kind_icons::icon_id`;
  `RowIcon::icon` carries the row's icon. An unknown name gets `kind`.
- The Content Browser's asset kinds (the `asset_search` type names and every `editor.asset_kinds` open kind) map
  through `icon_set::for_asset_kind`. An unknown kind gets `file`.

## `editor.icon_set`

Read-only. Reports the set as it is drawn under a theme.

| Param | Type | Default | Meaning |
|---|---|---|---|
| `theme` | string | the current theme | a built-in Theme choice: `default`, `amoled-night`, `paper`, `high-contrast`, `regia-dark`, `regia-light` |
| `saturation` | number 0-2 | the `appearance.icon_saturation` preference | the saturation to resolve with |
| `surface` | string | `panel` | `panel` or `viewport` |

```json
{ "theme": "paper" }
→ { "theme": "paper", "light": true, "surface": "panel", "saturation": 1.0, "min_contrast": 3.0,
    "panel": "#ece7db",
    "families": [ { "family": "2d", "color": "#2f5fd0", "contrast": 4.64 },
                  { "family": "ui", "color": "#23853a", "contrast": 3.79 } ],
    "icons": [ { "name": "texture", "family": "2d", "color": "#2f5fd0" } ],
    "kind_icons": [ { "name": "light", "icon": "light" }, { "name": "mesh", "icon": "cube" } ],
    "asset_kinds": [ { "kind": "sound_cue", "icon": "audio_graph" } ] }
```

The response above is shortened: `families` lists every family, `icons` every icon, `kind_icons` every Outliner
icon name and `asset_kinds` every mapped asset kind.

Errors (`invalid_params`):

- `theme` is not a built-in Theme choice.
- `surface` is neither `panel` nor `viewport`.
- `saturation` is outside 0-2, or `theme`, `surface` or `saturation` has the wrong type.

## The preference

`appearance.icon_saturation` (float 0-2, default 1) is set like every preference, with `editor.prefs_set`
([Editor preferences](editor-preferences.md)). It is a per-user setting and does not go on the undo stack.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.icon_set
```
