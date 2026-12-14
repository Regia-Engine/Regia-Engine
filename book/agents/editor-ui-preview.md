# Viewport UI preview (`editor.preview_theme`)

ADR-13377. Code: `regia_editor::ui_theme_preview`. The language half is `editor.preview_locale` and the text picker is
`editor.loc_text_pick`, both on [Editor Localization panel (agents)](editor-localization.md).

A viewport pane's toolbar has a **UI preview** menu for the game UI the pane shows (the edit world's runtime UI, or
the play world's while a session runs):

- **Theme**: **Game's own**, then every theme the world knows (its `UiThemes`, else the built-in set). A pick draws the
  runtime UI of the edit world and of the play world with that theme. Themes loaded after the menu initializes appear
  on the next editor frame.
- **Language**: **Source (`<locale>`)**, then the project's locales. This is the same preview language as the main
  toolbar's picker (`editor.preview_locale`).
- **Text picker**: turns the localization text picker on (hover text in a pane to see its key; see
  [the Localization page](editor-localization.md#text-picker)).

The theme preview writes `ActiveTheme` in both worlds and holds the scheme follower (`ThemeMode::follow`) off so it does
not switch to another theme while the preview lasts. Each world keeps the selection it had before (`SavedTheme`);
**Game's own** puts that back, the follower included. A play session started while a theme previews is drawn with it
from its first editor frame.

All of this is editor view state. It writes no file, pushes no undo step, and never marks the level dirty: the level's
dirty feed reads entity components and the level's resources, and the preview touches neither. Project settings are not
changed. The menu and its items are keyboard-reachable buttons with text names.

## Method

| Method | What it does |
|---|---|
| `editor.preview_theme { theme? }` | Set the preview theme. An empty string puts back the game's own selection; omitted reports. Answers `{ theme, themes, edit_world, shown }`: `theme` is the pick (`null` for the game's own), `themes` the names the pick may take, `edit_world` whether the edit world has a runtime `ActiveTheme`, and `shown` the theme it now draws with. The play world follows the next time the editor draws. |

```json
{ "method": "editor.preview_theme", "params": {} }
{ "method": "editor.preview_theme", "params": { "theme": "regia-light" } }
{ "method": "editor.preview_theme", "params": { "theme": "" } }
```

## Errors

Errors are `invalid_params` (or `not_found` for the `*_not_found` codes) with `data.reason`:

| Code | When |
|---|---|
| `ui_preview_theme_not_found` | `theme` is not one of `themes`. Nothing changes. |

The tests are in `crates/regia_editor/src/ui_theme_preview.rs`: `vpd12_theme_preview_applies_to_both_worlds_and_restores`,
`vpd12_pane_menu_requests_apply_from_the_play_world`, `vpd12_pane_menu_is_named_and_focusable` and
`vpd12_preview_never_dirties_the_level`. `vpd12_agent_dispatch_sets_reports_and_clears_theme` exercises the registered
method through protocol dispatch, including invalid requests, restoration of the scheme follower and the runtime-UI
presence flag after clearing. `vpd12_agent_dispatch_without_runtime_ui_reports_false` covers a world with no runtime
UI; `vpd12_menu_refreshes_late_loaded_themes` covers loading a theme after the menu initializes and choosing it.
