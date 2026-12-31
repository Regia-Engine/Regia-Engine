# Style crate (agents)

ADR-16640. Crate: `regia_style`. An application that is not the editor (a companion app, an add-on's own window, a
launcher) takes Regia's look from this crate: the design tokens, the type scale, the line icons and the brand fonts.
It links no other Regia crate, and no UI library unless you ask for one, so the app does not build the editor.

The editor and the runtime UI read the same crate. A token or icon changed here changes in all of them.

## Add it

```toml
[dependencies]
# Tokens, type scale, icon SVGs and font files as data, for any UI library:
regia_style = { path = "crates/regia_style" }
# The same plus egui buttons, text field, banner, icon textures and text styles:
# regia_style = { path = "crates/regia_style", features = ["egui"] }
```

| Feature | Default | Adds |
|---|---|---|
| none | always | `brand`, `design_tokens`, `metrics`, `color`, `color_ops`, `tokens` |
| `icons` | on | `icons`: the SVG text of every line icon |
| `fonts` | on | `fonts`: the TrueType bytes of the brand faces |
| `egui` | off | `controls`, `icon_image` and `text_styles`; turns on `icons` and `fonts` |

The icons and fonts have their own licences, listed in `docs/asset-licences.toml`. `regia_ui` turns both features off,
so a game build does not carry them.

## Read colors and sizes

`brand::builtin_brand_tokens` is the parsed brand token file. Its modes are `dark`, `amoled`, `light` and
`high-contrast`. Resolve a mode once and keep the result: resolving walks the whole table.

```rust
use regia_style::{brand::builtin_brand_tokens, fonts, icons::Icon, metrics::ThemeMetrics};

fn read_the_dark_mode() -> Result<(), Box<dyn std::error::Error>> {
    let dark = builtin_brand_tokens().resolve_mode(Some("dark"))?;
    let [r, g, b, _a] = dark.srgb8("surface.panel").ok_or("no panel color")?;
    let css = format!("#{r:02x}{g:02x}{b:02x}");
    assert_eq!(css.len(), 7);

    let sizes = ThemeMetrics::from_resolved(&dark, ThemeMetrics::brand_default());
    assert_eq!((sizes.type_body, sizes.type_title), (13.0, 22.0));

    // An icon is SVG text drawn with `currentColor`, so any SVG renderer can tint it.
    assert!(Icon::Folder.svg().contains("currentColor"));
    assert!(fonts::brand_font(fonts::GEIST).is_some());
    Ok(())
}
```

The token names, tiers and the `.tokens.ron` format are in [Design tokens and contrast gate
(agents)](design-tokens.md). `DesignTokenFile::load_file` reads an app's own token file in that format.

## Draw with egui

With the `egui` feature, build a `ControlPalette` from a mode and pass it to each control:

<!-- ignore-reason: fragment of an egui app: `ctx`, `ui` and `name` come from the app's own frame code -->
```rust,ignore
use regia_style::controls::{self, BannerKind, ButtonKind, ControlPalette};
use regia_style::{icons::Icon, metrics::ThemeMetrics, text_styles};

// Once, at start-up:
let palette = ControlPalette::brand("dark")?;
text_styles::apply_metrics(&ctx, &ThemeMetrics::brand_default());

// Each frame:
if controls::icon_button(ui, &palette, ButtonKind::Primary, Icon::Import, "Import").clicked() {
    // ...
}
controls::text_field(ui, &palette, &mut name, "Project name");
controls::banner(ui, &palette, BannerKind::Error, "The folder does not exist.");
```

- `ControlPalette::from_resolved` takes any resolved mode, including one from an app's own token file. It returns
  `UnknownToken` naming the token when a required color is missing.
- `text_styles::apply_metrics` sets text sizes and spacing. It does not install fonts: put
  `text_styles::brand_font_data(name)` into the app's `egui::FontDefinitions` and call `ctx.set_fonts`.
- `icon_image::icon(ui, Icon, size)` draws an icon alone. Textures are cached per icon, pixel size and color.
- The app must use the workspace's egui version, or its `egui::Ui` is a different type.

The editor's own wrappers (`regia_editor::controls`, `regia_editor::icons`) call these functions with the active
editor theme; see [Editor line icons (agents)](editor-icons.md).

## Checks

`cargo xtask check-layers` reads the crate's resolved dependency tree twice. With every feature on it must contain no
other workspace crate. With the default features it must also contain no `egui`, no other egui crate and no `resvg`.
