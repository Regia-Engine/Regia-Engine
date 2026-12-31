# Editor preferences, keymap, layout and project settings

ADR-2321. Code: `regia_editor::{editor_prefs, editor_keymap, editor_layout, project_settings_ext, prefs_panel,
baseline_agent}`.

The editor keeps four kinds of settings, each with a panel and an agent surface:

| What | Where it is stored | Panel | Methods |
|---|---|---|---|
| Preferences (typed per-user settings) | `<user config>/regia/editor_prefs.ron` | Edit ▸ Preferences… (Settings tab; Theme tab for the theme, accent, every token and the diagnostic colors) | `editor.prefs_get`, `editor.prefs_set`, `editor.prefs_reset`, `editor.prefs_panel` |
| Keymap (user shortcuts of editor commands) | `<user config>/regia/editor_keymap.ron` | Edit ▸ Preferences… (Keymap tab), F2 in the palette | `editor.keymap_get`, `editor.keymap_bind`, `editor.keymap_import`, `editor.keymap_export`, `editor.keymap_reset` |
| Dock layout | `<project>/.regia/editor_layout.ron`, and the user's default in `<user config>/regia/editor_layout.ron` | View ▸ Save layout to project / Save layout as my default / Reset layout | `editor.layout_get`, `editor.layout_save`, `editor.layout_apply`, `editor.layout_reset` |
| Project settings | `Regia.toml` (unknown keys kept), `config/input.ron` | Edit ▸ Project settings… | `editor.project_settings_get`, `editor.project_settings_set`, `editor.project_input_edit` |

`<user config>` is `$REGIA_EDITOR_CONFIG_DIR` when set (the files live directly in it). On Windows it is `%APPDATA%`, then
`%USERPROFILE%` (`XDG_CONFIG_HOME`/`HOME` set by Git Bash/MSYS are ignored there). Elsewhere it is
`$XDG_CONFIG_HOME`, then `$HOME/.config`, then `$APPDATA`, then `%USERPROFILE%`. The editor appends `regia` to the base.

When there is no such folder, nothing is written anywhere else: preferences, keymap, recent projects and favorites
last for the session (ADR-16830). `read_only` in `editor.prefs_get` and `editor.keymap_get` then starts with one of
two codes:

| Code | Meaning | Fix |
|---|---|---|
| `config_dir_unresolved` | None of the variables holds a full path | Set `REGIA_EDITOR_CONFIG_DIR` to a folder and start the editor again |
| `config_dir_remote` | The variable that decides (the message names it) holds a network share, a device or a verbatim `\\?\` path | Set `REGIA_EDITOR_CONFIG_DIR` to a folder on this computer |

The editor binary reads the files on its first frame and writes them when they change
(atomic write: temp file, then rename). A world without
`editor_prefs::EditorConfigPaths` keeps everything for the session, which is how tests stay hermetic.

## Preferences

| Key | Kind | Default | Does |
|---|---|---|---|
| `appearance.theme` | choice `default`, `regia-dark`, `regia-light`, `high-contrast` | `default` | the editor's colors (same as `editor.set_theme { ui_theme }`; `high-contrast` is the editor's own AAA theme, [Editor theme](theme.md#high-contrast)). Unset, the OS high contrast setting picks `high-contrast` |
| `appearance.ui_scale` | float 0.5 to 3.0 | 1.0 | zoom of the whole interface, on top of the display scale (pixels per point = display scale x this, ADR-8589) |
| `appearance.text_scale` | float 0.8 to 2.0 | 1.0 | size of the editor's text, separate from the UI scale (egui text styles; spacing and icons keep their size). Unset, it follows the OS text size |
| `appearance.language` | text (`system` or a language tag) | `system` | the editor's interface language; the Preferences panel shows it as a drop-down of the loaded languages; a change switches it live, and `--editor-language` and `REGIA_EDITOR_LANGUAGE` win over it at start-up ([Editor interface language](editor-language.md)) |
| `appearance.language_test_locales` | bool | false | list the test locales `en-XA`, `en-XD` and `ar-XB` in the language picker ([Editor interface language](editor-language.md)) |
| `appearance.reduced_motion` | bool | false | no overlay fades; the braille spinner is a static `…` and the progress block is parked ([Motion and density](#motion-and-density), ADR-8705). Unset, it follows the OS |
| `appearance.density` | choice `compact`, `comfortable` | `compact` | control height: `compact` 24 points (the desktop default), `comfortable` 44 points ([Motion and density](#motion-and-density)) |
| `appearance.tooltip_delay` | choice `short`, `normal`, `long`, `off` | `normal` | how long the pointer rests on a control before its tooltip shows: 0.25 s, 0.5 s, 1.5 s, or never; applies in the next frame ([Motion and density](#motion-and-density)) |
| `appearance.overlay_blur` | bool | false | windows, menus, popups and tooltips show the editor behind them blurred through a translucent fill; off under `appearance.reduced_motion` ([Editor motion: backdrop blur](editor-motion.md#backdrop-blur), ADR-12879) |
| `appearance.custom_theme` | text (a saved theme name) | empty | the saved custom theme in use (`themes/<name>.editor_theme.ron` in the user config directory); empty uses `appearance.theme`. Set by Save theme as… and `editor.theme_save` / `editor.theme_import` ([Editor theme](theme.md#saved-themes)) |
| `appearance.color_error` | text `#rrggbb` or empty | empty | error color of the Output Log, the Problems panel, status lines and badges; empty uses the theme's |
| `appearance.color_warning` | text `#rrggbb` or empty | empty | warning color (also the content browser's warning badges and the unsaved-changes label) |
| `appearance.color_info` | text `#rrggbb` or empty | empty | info color of the Output Log and the Problems panel |
| `appearance.color_success` | text `#rrggbb` or empty | empty | color of passing checks and valid items |
| `appearance.color_selection` | text `#rrggbb` or empty | empty | the viewport's selection outline (`overlay.selection_outline`); empty uses the theme's ([Selection and gizmo look](theme.md#selection-and-gizmo-look)) |
| `appearance.color_selection_hover` | text `#rrggbb` or empty | empty | the ring around the entity under the pointer, drawn at half strength (`overlay.selection_hover`) |
| `appearance.color_selection_locked` | text `#rrggbb` or empty | empty | the selection outline of a locked entity (`overlay.selection_locked`) |
| `appearance.color_gizmo_hover` | text `#rrggbb` or empty | empty | the transform gizmo handle under the pointer or being dragged (`overlay.gizmo_hover`); empty uses the theme's, which by default is the handle's own axis color |
| `appearance.gizmo_size` | float 0 to 300 | 0 | the transform gizmo's size in points, 20 to 300 (`overlay.gizmo_size`); 0 uses the theme's (75) |
| `appearance.gizmo_opacity` | float 0 to 1 | 0 | the opacity of the gizmo handles the pointer is not on, 0.1 to 1 (`overlay.gizmo_opacity`); 0 uses the theme's (0.7) |
| `appearance.color_vision` | choice `off`, `protanopia`, `deuteranopia`, `tritanopia`, `compensate-protanopia`, `compensate-deuteranopia`, `compensate-tritanopia` | `off` | the View ▸ Color Vision filter on the editor chrome and the viewport; View ▸ Color Vision and `editor.color_vision` write it, so the choice is kept for the next session (a partial `severity` is not saved) ([Color vision](theme.md#color-vision)) |
| `appearance.icon_saturation` | float 0-2 | 1 | how vivid the editor's colored icons are: 0 gray, 1 as designed, 2 twice as vivid; icons on panels keep 3:1 contrast at every value ([Editor icon set](editor-icon-set.md)) |
| `camera.fly_speed` | float 0.1 to 500 | 6.0 | the viewport camera's fly speed when a session starts (m/s) |
| `camera.field_of_view` | float 20 to 120 | 60.0 | the viewport camera's vertical field of view (degrees) |
| `viewport.grid` | bool | true | grid shown at start |
| `viewport.realtime` | bool | false | viewport redraws every frame at start; off, it redraws on change and idles (ADR-10809) |
| `viewport.camera_preview` | choice `off`, `small`, `medium`, `large` | `medium` | size of the selected scene camera's picture-in-picture preview ([Viewport tools](viewport-tools.md#pilot-look-through-camera-preview-screenshots-and-guides)) |
| `viewport.restore_cameras_after_play` | bool | `true` | when play stops, every viewport pane's camera goes back to its pose from when play began; off, the main viewport keeps the view play ended on (ADR-14929) |
| `viewport.box_select_mode` | choice `touching`, `enclosed`, `direction` | `touching` | whether a box or lasso drag selects what it touches, what it encloses, or decides by drag direction (right encloses) ([Box select modes](box-select-modes.md)) |
| `viewport.box_select_occluded` | bool | `false` | a box or lasso also selects objects hidden behind others, by their bounds ([Box select modes](box-select-modes.md)) |
| `autosave.interval_minutes` | int 0 to 120 | 5 | crash-recovery autosave interval; 0 turns it off |
| `history.keep_autosaves` | int 0 to 100 | 10 | autosave versions kept per level and document ([Version history](editor-autosave.md#version-history)); 0 keeps none |
| `history.keep_saves` | int 0 to 100 | 10 | manual-save versions kept per level and document; 0 keeps none |
| `history.max_mb` | int 1 to 100000 | 512 | size cap of the project's version history; the oldest versions go first |
| `layout.restore` | bool | true | open a project with its saved layout (else the user's default, else the built-in one) |
| `layout.save_on_exit` | bool | true | save the dock layout into the project when the editor closes |
| `layout.workspace_modes` | text up to 8192 bytes | empty | persisted editor mode overrides per workspace as a JSON map of workspace id to mode id (`world`, `terrain`, `tiles2d`, `animation`, `ui_design`, `modeling`; ADR-14111) |
| `code.editor_command` | text | empty | what a click on `file:line` in the Output Log runs: `code`, `zed`, `$EDITOR`, or a command with `{file}`, `{line}` and `{col}`; empty uses `[editor] code_editor` of `.regia/agent.toml`, then `$VISUAL` and `$EDITOR`. The owner's only: `editor.prefs_set` refuses it with `pref_owner_only` ([Viewport tools](viewport-tools.md)) |
| `launch.auto_reload_code` | bool | false | automatically rebuild and reload Rust code into a running launched game when source files are saved or `.regia/launch/reload-trigger` is created ([Launch standalone and on an Android device](editor-launch.md#ide-code-watch-editorlaunch_code_watch-cod-01-adr-14453), ADR-14892) |
| `launch.code_reload_debounce_ms` | int 0 to 30000 | 500 | quiet delay in milliseconds after the last Rust source save before automatically rebuilding and reloading a running launched game |
| `procgen.hit.<tool>.terrain` | bool | true | the procedural `<tool>` (`path`, `area`, `paint`, `box`) may land on terrain ([Procedural graph editor](procgen-editor.md#placement-tools)) |
| `procgen.hit.<tool>.meshes` | bool | true | the procedural `<tool>` may land on meshes |
| `procgen.hit.<tool>.skip_generated` | bool | true | the procedural `<tool>` ignores entities a generator made |
| `procgen.hit.<tool>.physics_mask` | int 0 to 4294967295 | 4294967295 | render layers (a bit each) a mesh must be on for the procedural `<tool>` to land on it |
| `play.window_width` | int 160 to 16384 | 1280 | width of the separate play window, physical pixels; written when the window closes ([The play window](pie-modes.md#the-play-window)) |
| `play.window_height` | int 120 to 16384 | 720 | height of the separate play window, physical pixels |
| `play.window_placed` | bool | false | open the play window where the last one was; off lets the window system place it (Wayland always does) |
| `play.window_x` | int -65536 to 65536 | 0 | the play window's left edge on the desktop, used when `play.window_placed` is on |
| `play.window_y` | int -65536 to 65536 | 0 | the play window's top edge on the desktop, used when `play.window_placed` is on |
| `play.resolution` | choice `window`, `hd_720`, `hd_1080`, `phone_9_16_portrait`, `phone_9_19_5_portrait`, `phone_9_19_5_landscape`, `tablet_3_4_portrait`, `tablet_3_4_landscape`, `custom` | `window` | the size the play world renders at in the play window, scaled to fit with bars ([Play resolution](pie-modes.md#play-resolution)); the toolbar's ⛶ menu sets it |
| `play.resolution_width` | int 16 to 16384 | 1280 | width of the custom play resolution, used when `play.resolution` is `custom` |
| `play.resolution_height` | int 16 to 16384 | 720 | height of the custom play resolution, used when `play.resolution` is `custom` |
| `play.default_mode` | choice `viewport`, `window`, `simulate` | `viewport` | how the Play button starts play until a session has started; after that it repeats the last play mode ([Play button mode](pie-modes.md#play-button-mode)); Quick settings sets it |
| `camera.invert_orbit_x` | bool | false | horizontal orbit drags turn the camera the other way ([Viewport tools](viewport-tools.md), ADR-7755) |
| `camera.invert_orbit_y` | bool | false | vertical orbit drags tilt the camera the other way |
| `camera.invert_pan_x` | bool | false | horizontal pan drags move the view the other way |
| `camera.invert_pan_y` | bool | false | vertical pan drags move the view the other way |
| `camera.invert_fly_y` | bool | false | vertical look drags while flying (secondary button) tilt the other way |
| `camera.invert_wheel` | bool | false | the wheel zooms (and changes the fly speed) the other way |
| `camera.speed_with_distance` | bool | false | the fly speed grows with the distance to the orbit target (the set speed at 8 m) |
| `camera.orbit_selection` | bool | false | orbit drags turn around the selection's center without framing it first (the target when nothing is selected) |
| `camera.zoom_to_cursor` | bool | true | the wheel zooms toward the point under the pointer instead of the view center |
| `camera.trackpad_scroll` | choice `auto`, `pan`, `zoom` | `auto` | what two-finger trackpad scrolling does in the viewport: `auto` pans on macOS and zooms like a wheel elsewhere, `pan` pans (pinch zooms, Cmd+scroll zooms), `zoom` zooms; a mouse wheel always zooms (ADR-10152, [macOS editor](macos-editor.md)) |
| `camera.navigation_preset` | choice `regia_default`, `three_button`, `numpad` | `regia_default` | mouse chords and view keys: the default, three-button mouse emulation (Alt+Shift+left pans), or numpad emulation (the number row as a keypad for views) |
| `camera.top_row_as_keypad` | bool | false | the number row acts as the numeric keypad: the keypad layout's views (8 top, 2 bottom, 6 side, 4 opposite side, 5 front, 0 perspective) and camera steps (1 and 3 orbit left and right, 7 and 9 up and down by 15°, Alt+1 turns around, Alt+0 toggles perspective and orthographic) whatever `camera.navigation_preset` says; a physical keypad always follows that layout ([Axis widget and keypad steps](viewport-axis-widget.md)) |
| `camera.link_ortho` | bool | false | panning or zooming one orthographic pane moves the others so they stay in register ([Viewport tools](viewport-tools.md#orthographic-panes-depth-fit-and-linked-panes-adr-14910), ADR-14910) |
| `camera.ortho_depth` | choice `level`, `selection` | `level` | what an orthographic pane's clip range holds in depth: the whole level, or the selection (the level when nothing is selected) |
| `camera.near_clip` | float 0.001 to 100 | 0.1 | the perspective viewport's near clip plane when a session starts (m); far stays at least ten times near, and a change of near and far together is checked as a pair (ADR-7797) |
| `camera.far_clip` | float 1 to 100000 | 4000.0 | the perspective viewport's far clip plane when a session starts (m) |
| `inspector.linked_vectors` | text up to 1024 bytes | empty | vector fields edited with linked components (`Transform.scale,Decal.size`); the inspector's chain toggle beside a Vec2/Vec3 field adds or removes its entry |
| `color.swatches` | text, at most 320 bytes | empty | the color picker's saved swatches, `#rrggbbaa` separated by commas ([Color picker](inspector.md#color-picker-adr-7786)); `editor.color_swatches` edits it |
| `color.recent` | text, at most 120 bytes | empty | the color picker's recent colors, newest first |
| `content.filter_chips` | text, at most 16384 bytes | empty | the Content Browser's own filter chips, a JSON list of `{ name, query, color }` ([Filter chips](content-chips.md)); `editor.content_chips` edits it |
| `content.terminal_command` | text, at most 1024 bytes | empty | what Open folder in terminal runs; `{dir}` stands for the folder, which is also the working directory; empty picks an OS default. The owner's only: `editor.prefs_set` refuses it with `pref_owner_only` ([Copy menu and open externally](content-browser.md#copy-menu-and-open-externally-adr-14936)) |
| `content.external_programs` | text, at most 4096 bytes | empty | what Open in external program runs per extension, `png,jpg=gimp {file}; blend=blender`; other extensions open with the OS default. The owner's only, like `content.terminal_command` |
| `vcs.git_command` | text | empty | the git program the Revision Control window runs (a path, or a name on `PATH`); empty uses `git` from `PATH`. The owner's only: `editor.prefs_set` refuses it with `pref_owner_only` ([Revision control](revision-control.md)) |
| `ui.floating_windows` | choice `os`, `in_window` | `os` on Linux and Windows, `in_window` elsewhere | where a floated panel goes: its own OS window, or a window inside the main editor window (single-window mode; [Floated panels and OS windows](editor-os-windows.md), ADR-7821) |
| `vcs.lock_on_edit` | choice `ask`, `always`, `never` | `ask` | what the first edit of a lockable file (git LFS) does: ask whether to lock it, lock it, or nothing ([Revision control](revision-control.md#file-locks-git-lfs)) |
| `vcs.lockable_read_only` | bool | false | show lockable files you do not lock with a read-only badge in the Content Browser |
| `play.window_placement` | choice `remembered`, `centered`, `system` | `remembered` | where the play window opens: where it was last closed (centered when that spot is on no monitor now), centered on `play.window_monitor`, or wherever the window system puts it ([Window placement and always on top](pie-modes.md#window-placement-and-always-on-top)) |
| `play.window_monitor` | int -1 to 31 | -1 | monitor a centered play window opens on, from 0; -1 (or a number past the last monitor) uses the editor window's |
| `play.window_on_top` | bool | false | keep the play window above other windows while it is open; also applies to an open window |
| `play.tab_on_play` | choice `none`, `viewport`, `output_log`, `outliner`, `inspector`, `content`, `net`, `problems` | `none` | dock tab brought forward when a play session starts ([The dock on play and stop](pie-modes.md#the-dock-on-play-and-stop)) |
| `play.tab_on_stop` | choice as `play.tab_on_play` | `none` | dock tab brought forward when a play session ends |
| `play.clear_log_on_play` | bool | false | empty the Output Log when a play session starts (the engine's log ring and file are untouched) |
| `search.meaning.enabled` | bool | false | rank assets by a description in words: universal search's meaning group (`d:`) and `editor.meaning_search` ([Meaning search](meaning-search.md), ADR-13135); the local provider sends nothing anywhere |
| `search.meaning.provider` | choice `local`, `command` | `local` | what turns descriptions and asset names into meaning: `local` runs on this machine; `command` runs the program in `search.meaning.command` ([The command provider](meaning-search.md#the-command-provider), ADR-13623). The owner's only: `editor.prefs_set` refuses it with `pref_owner_only` |
| `search.meaning.command` | text | empty | the program the `command` provider runs, with its arguments; it reads a JSON request of texts and writes one vector per text. The owner's only: `editor.prefs_set` refuses it with `pref_owner_only` |
| `graphics.backend` | choice `auto`, `vulkan`, `dx12`, `metal` | `auto` | the graphics API the editor window starts on, at the next start. A picked backend is never replaced on its own: when it fails, the editor names it, offers the next safer choice and stops; `regia-editor --graphics-backend <name>` wins for one launch ([Start-up report](startup.md#a-backend-the-user-picked), ADR-16870) |

The theme, the text scale and reduced motion follow the OS accessibility settings until they are set, also while the
editor runs. A set value wins, even when it is the default; a reset returns to the OS value
([OS accessibility settings](ui-os-accessibility.md), ADR-16831).

The other defaults are the editor's behavior before preferences existed: without a file nothing changes. The first frame
applies only the settings that are not at their default; later frames apply the ones whose value changed. The
Preferences window searches labels, keys and descriptions, shows a Reset button beside every changed row and a "Reset all
to defaults" button.

`editor.prefs_get { query? }` returns `{ query, count, prefs: [{ key, category, label, description, kind, value, effective,
source, default, is_default, changed, min, max, choices }], path, format_version, generation, saved, read_only,
diagnostics, unknown_keys }`. `value` is the stored value or the default, `effective` the value in force, and `source` where
that comes from: `user`, `os` or `default`. Read-only.

`editor.prefs_set { values }` sets several keys at once, all or nothing: if one value is refused, none changes. An integer
is accepted for a float setting. Returns the `prefs_get` result plus `changed` (the keys whose value changed). Mutating;
permission `edit_scene`.

`editor.prefs_reset { keys? }` returns the named keys (or every key) to the default (the OS value for the three keys
that follow it) and adds `reset`. Mutating;
permission `edit_scene`.

`editor.prefs_panel { tab?, query? }` opens the Preferences tab on the next frame and sets which tab it shows
(`"settings"`, `"keymap"` or `"theme"`) and its search text, as a person would; returns `{ tab, query, matches }` (the preference
keys the search matches). Mutating; permission `edit_scene`.

```json
{"method": "editor.prefs_set", "params": {"values": {"appearance.ui_scale": 1.25, "autosave.interval_minutes": 0}}}
```

### The file

```ron
(
    format_version: 1,
    values: { "appearance.ui_scale": Float(1.25), "camera.fly_speed": Float(12.0) },
)
```

Only values that differ from the defaults are stored, and any value set for the three keys that follow the OS. Reading: a file without `format_version` reads as version 1; a
newer version is refused and the file is left untouched (the editor then does not write it this session, `read_only`
says why); keys this build does not know are kept and written back, so a newer editor's settings survive a save by an
older one; a value of the wrong kind or out of range is dropped with a diagnostic and the default applies. Version 1 is
the first; there are no migration steps yet (`editor_prefs::prefs_migration_sources`).

## Keymap

Every editor command in the palette registry (`command_palette::COMMANDS`) can have a user shortcut: in the palette (F2
on a row), in Preferences ▸ Keymap (Set…, Default), or through `editor.command { bind }` and `editor.keymap_bind`. The
keymap is saved when it changes, whichever way it changed. Commands added for this page: `gizmo.translate` (W), `gizmo.rotate`
(E), `gizmo.scale` (R), `window.preferences`, `window.project_settings`, `layout.save`, `layout.save_default`,
`layout.reset`. The viewport reads W, E, R and F (`view.frame_selection`) itself while it has the pointer; when one of
those commands has a user shortcut, the viewport leaves its built-in key alone, so the binding replaces it. The viewport's
fly keys, its placement keys and the outliner's keys are commands too (ADR-2696; the table is in
[Viewport tools](viewport-tools.md)).

**Conflicts.** A user chord on one command that equals another command's built-in shortcut (Ctrl+Z is Undo's, A is
`camera.fly_left`'s, Delete is `outliner.delete`'s) or a fixed editor key (Ctrl+Y redo, Ctrl+Shift+P the palette) is listed
in `conflicts`: the user shortcut wins while it is bound, and the list says what it hides. A built-in shortcut stops counting once its own command has a user chord. Ctrl+Shift+P cannot
be bound at all. Binding a chord that another command's user shortcut holds moves it (reported as `moved` /
`moved_from`).

`editor.keymap_get` returns `{ commands: [{ id, category, title, shortcut, default_shortcut, user, mouse, mouse_scope }], conflicts: [{ keys,
command, shadows }], path, format_version, saved, read_only, problems, unknown_commands }`. Read-only.

`editor.keymap_bind { bindings?: { id: "Ctrl+Shift+G" | null }, mouse?: { id: "Ctrl+MouseBack" | null } }` sets or clears user shortcuts, all or nothing, and adds
`moved: [{ keys, from, to }]`. Mutating; permission `edit_scene`.

`editor.keymap_import { path | text, mode?, dry_run? }` reads a keymap file (relative to the project, or an absolute
path under the project or the temp directory; anything else, `..` or a symlink leading out is `path_outside_project`;
at most 1 MiB) and merges it into the current keymap (`mode: "merge"`, default) or replaces it (`"replace"`). It adds `import: {
applied, moved_from, problems: [{ kind, message }], dry_run }`; with `dry_run` nothing changes and `conflicts` describes
the would-be keymap. Mutating; permission `edit_scene`.

`editor.keymap_export { path }` writes the user shortcuts (plus bindings of commands this build does not know) to a file
another editor can import; returns `{ path, bindings }`. The path follows the same rule as the import, and the file
name must end in `keymap.ron` (`my.keymap.ron`), else `bad_path`, so an export never writes over another document. Mutating; permission `edit_scene`.

`editor.keymap_reset` removes every user shortcut and adds `cleared`. Mutating; permission `edit_scene`.

```json
{"method": "editor.keymap_bind", "params": {"bindings": {"window.preferences": "Ctrl+Comma"}}}
```

### The file

```ron
(
    format_version: 2,
    bindings: { "view.toggle_grid": "Ctrl+G", "window.preferences": "Ctrl+Comma" },
    mouse: { "view.frame_selection": "MouseMiddle" },
)
```

Chords are written `Ctrl+Alt+Shift+Key` (`Ctrl` is Cmd on macOS; key names are egui's: `K`, `F5`, `Space`, `Comma`).
Reading keeps bindings of unknown command ids (`unknown_command` problem, written back), drops chords that do not parse
(`bad_chord`) and Ctrl+Shift+P (`reserved`), and when two commands claim one chord keeps the first in id order
(`duplicate`). Mouse entries follow the same rules (`bad_mouse`, `held_command`). Version 1 has no `mouse` map and loads
as is; the next save writes version 2 (`editor_keymap::keymap_migration_sources`).

## Layout

The layout is the dock's main surface as a tree of tab groups and splits naming panels by id (`viewport`, `outliner`,
`inspector`, `content`, `output_log`, `material`, `project_settings`, `preferences`, ...; `editor.layout_get` lists the
ones shown). A project opens with its `.regia/editor_layout.ron`, else the user's default layout, else the built-in one
(Preferences ▸ Layout ▸ Restore saved layout turns this off). The editor saves the layout into the project on exit
(Preferences ▸ Layout ▸ Save layout on exit).

Restoring normalizes: unknown ids, extension panels (they come back when their extension registers them) and repeated
panels are dropped; an empty tab group collapses its split; fractions are clamped to 0.05..0.95 (NaN becomes 0.5); a
panel of the built-in layout that the saving editor did not have (`known_panels`) joins the Content tab group, so a panel
a newer build adds is never hidden by an old file, while a panel the user closed stays closed. Nesting deeper than 10
splits or more than 512 tabs is refused (`layout_invalid`).

**Utility panels** (layout v4, ADR-12507). A docked or floating utility panel is saved as `utility:<id>` with its
definition id (`starter/rename_with_prefix`). Restoring loads the definition into the tab where the file put it; a
definition the project no longer has is dropped and listed in `dropped` (`editor.layout_get`), with a warning in the log.

**Layout version 5** (ADR-15815). The same file also keeps, across a restart, the slot of each manually closed tab
(`closed_tabs`; reopening puts the tab back in that leaf), the perspective grid plane and major interval (`grid`;
absent restores XZ and 10), the motion-database editor window (`motion_db`, also the tab `utility:motion_db` beside
Motion Matching while the window is open) and each pinned Inspector's rectangle, OS-window flag and open flag
(`pinned_inspectors`). A rectangle that sat on a monitor this session does not have is moved onto the main window's
monitor. A version 1 to 4 file still reads: no closed tabs, the built-in grid, the database window closed, and no
pinned places. `regia upgrade-project` rewrites only `format_version`. A newer file is refused (`layout_newer`) and
left untouched.

**Floating windows** (ADR-2771). Windows torn off the dock are saved and restored: each is saved as one flat tab group
(a window holding a split keeps all its panels as tabs) with its rectangle once it has been drawn (`rect`: x, y, width,
height in points). Restoring applies the same normalization as the main surface (a panel is in one place only; a window
left with no panel is dropped; at most 32 windows). A window that no longer fits the screen (a smaller monitor) is moved
back on it and shrunk to fit, never below 160 by 100 points. `editor.layout_get` lists them under `layout.floating`.

`editor.layout_get` returns `{ layout: { format_version, root, known_panels, floating, instances, closed_tabs, grid, motion_db, pinned_inspectors } | null, panels, source, dropped, added,
pending_requests, format_version, panel_regions, pixels_per_point, focused_widget }`; `source` is `default`, `project`, `user` or `session`; `layout` is `null` before the
editor window drew its first frame. Read-only.

Since ADR-7955, `panel_regions` maps the panels drawn in the latest UI pass to `[x, y, width, height]` in
logical points. These are clipped body rectangles, excluding dock tab bars and surrounding chrome; closed or
hidden panels have no entry. Multiply by `pixels_per_point` to crop `seeing.screenshot` pixels (round inward).
`focused_widget` is the actual egui keyboard-focus ID as an opaque string, or `null` for no focused widget.
Compare IDs only within the same editor session. Before a window has drawn, regions are empty and scale/focus
are null. The observations are reset every pass and are never saved into `.regia/editor_layout.ron`.
Layout save/apply/reset replies include the same observations; a queued change is visible only after drawing.


`editor.layout_save { scope? }` writes the shown layout into the project (`scope: "project"`, default), as the user's
default (`"user"`), or as the active mode's layout override (`"mode"`, under `<user config>/regia/layouts/modes/<mode>.editor_layout.ron`;
only while the built-in workspace that declares the mode is active, else `bad_scope`: World mode has no per-mode
layout, and neither does a workspace that is not the mode's own) and adds `saved_to`. A mode save restores temporarily profile-hidden panels
in its canonical workspace layout, keeping manually closed panels closed (ADR-14380). A file written by a newer editor is not
overwritten (`layout_newer`). Mutating; permission `edit_scene`.

`editor.layout_apply { layout?, open?, hide?, reload? }` queues layout changes for the next frame: `layout` shows a layout in the
shape `layout_get` returns (validated now: a layout naming no panel is refused), `open` brings a panel (or `utility:<id>`) forward by id
(restoring its remembered hidden slot when closed, else adding its tab), `hide` closes a panel (or `utility:<id>`) while remembering its exact dock slot, `reload` re-reads the saved layout. Adds `queued`. Mutating; permission `edit_scene`.

`editor.layout_reset` queues the built-in layout and adds `queued` and `deletes`: the layout override file the reset removes on its
frame (`<user config>/regia/layouts/modes/<mode>.editor_layout.ron` on the workspace that declares the active mode,
`layouts/modes/ws_<workspace>.editor_layout.ron` on another built-in World-mode workspace; `[]` when the active workspace
owns none). The project layout and the named layouts are not touched. Mutating; permission `edit_scene`.

```json
{"method": "editor.layout_reset", "params": {}}
```

```json
{"method": "editor.layout_apply", "params": {"open": "preferences"}}
```

### The file

```ron
(
    format_version: 2,
    root: Split(axis: Horizontal, fraction: 0.17,
        first: Tabs(tabs: ["outliner"], active: 0),
        second: Tabs(tabs: ["viewport", "content"], active: 0)),
    known_panels: ["viewport", "outliner", "content"],
    floating: [(tabs: ["problems"], active: 0, rect: Some((40.0, 60.0, 480.0, 320.0)))],
)
```

`axis: Horizontal` puts `first` on the left, `Vertical` on top; `fraction` is `first`'s share. Versioning is as for
preferences. Version 2 added `floating`; migration step 1 to 2 (`editor_layout::layout_migration_sources`) is "read the
file as it is": a version 1 file has no floating windows and is written back as version 2 the next time the layout is
saved. An older editor refuses a version 2 file as newer and leaves it untouched.

## Project settings

Edit ▸ Project settings… opens the `Regia.toml` page: name, id, version, build number, organization, the default level
(`startup_level`, picked from the project's `.level.ron` files and level folders), the platform targets (one
`[platforms.<os>]` table each for `linux`, `windows`, `android`, `macos`; macOS is a shipping platform, ADR-8821, and `regia package` reads its table in `crates/regia_cli/src/commands/package_macos.rs`) with each target's quality
preset (`render_profile`: `MobileLow`, `MobileHigh`, `DesktopLow`, `DesktopHigh`, `DesktopUltra`, `Deck`, `Cinematic`, or
the engine default), the content chunk rules, the XR section, and the input maps in
`config/input.ron` (actions, contexts, bindings) with its problems (a binding writing an undeclared action, an action
nothing binds). The input maps can be edited there too: add or
remove an action (with its kind), add a binding to a context (the input in the file's RON form, `Key("Space")`,
`GamepadButton(South)`; a missing context is created) or remove one; `config/input.ron` is written at once (created when
missing) in canonical RON, so comments and hand formatting in it are not kept. Every key the page does not model is
kept. Save refuses an unknown render profile, a default level that
is not a level or leaves `assets/`, and an empty version; an unknown `[platforms.<os>]` table is a warning and is kept.
Each context also shows its priority and "Consumes lower" switch, and each binding its modifiers and triggers as RON
lists (`[Scale((2.0, 2.0, 1.0)), InvertY(true)]`, `[Pressed, Hold(0.5)]`; `[]` clears), changed with the **Set modifiers
and triggers** button. A write is refused when a trigger time is not a positive number, a `Chord` names an action that is
not declared (or the binding's own), or a modifier has a number that is not finite. **Conflicts** are listed under the
maps: two actions on one input in one context with a trigger in common, the same input bound to the same action twice,
and a consuming context that evaluates first (higher priority, or equal priority and a name that sorts first, the
runtime's order) and hides the other context's binding of the same input. Every write is one
undo step (Ctrl+Z restores `config/input.ron` byte for byte, or removes it when the write created it).

What the save keeps: every action, context (with priority and `consume_lower`), binding, modifier, trigger, and the
`spacemouse` section. What it loses: comments, the order of keys and hand formatting (the file is rewritten in canonical
RON; this was already so for the action and binding edits).

`editor.project_settings_get` returns `{ project: { name, id, version, build_number, organization, startup_level },
platforms: { linux|windows|android|macos: { enabled, render_profile } }, render_profiles, levels, input: { path, actions:
[{ name, kind }], contexts: [{ name, priority, consume_lower, bindings: [{ action, input, modifiers, triggers }] }], problems, conflicts } | { error } |
null, config_files, problems: [{ key, message, blocks_save }] }`. Read-only.

`editor.project_settings_set { project?, platforms?, content?, save? }` edits the same fields: `project: { name?, id?, version?,
build_number?, organization?, startup_level? }` (`startup_level` relative to `assets/`, `""` clears it), `platforms: {
<os>: { enabled?, render_profile? } }` (`render_profile` accepts `mobile_high`-style spellings and stores the canonical
name; `null` returns to the engine default; disabling a target removes its table), `content: { base_url? }` (the
`[content]` chunk host of the page's **Chunk host** field, trimmed; `""` removes the key; ADR-7747). The `get`
result reports it as `content: { base_url }`. Nothing is written when a value is
refused. `save: false` validates without writing. Returns the `get` result plus `saved`; a save reloads the Project
Settings panel unless it has unsaved edits. Mutating; permission `edit_scene`.

```json
{"method": "editor.project_settings_set", "params": {"platforms": {"android": {"render_profile": "MobileHigh"}}}}
```

`editor.project_input_edit { edits }` applies input-map edits in order, all or nothing: `{ op: "add_action", name, kind }`
(`Button`, `Axis1D`, `Axis2D`, `Axis3D`), `{ op: "remove_action", name }` (its bindings in every context go too),
`{ op: "add_binding", context?, action, input }` (`context` defaults to `Gameplay`; the action must be declared) and
`{ op: "remove_binding", context, index }`, and (ADR-2771) `{ op: "set_context", context, priority?, consume_lower? }` (a
missing context is created), `{ op: "set_modifiers", context, index, modifiers }` and `{ op: "set_triggers", context,
index, triggers }` where `modifiers` and `triggers` are RON list text as in the file. Returns `{ input }` in the
`project_settings_get` shape, with each binding's `modifiers` and `triggers` and the input's `conflicts`. One call is one
undo step (`editor.undo`). Mutating; permission `edit_scene`.

```json
{"method": "editor.project_input_edit", "params": {"edits": [{"op": "add_action", "name": "Jump", "kind": "Button"}, {"op": "add_binding", "action": "Jump", "input": "Key(\"Space\")"}]}}
```

`editor.project_settings_set` also accepts `package_hygiene` (ADR-8244). The object may set
`max_memory_bytes`, `max_file_bytes`, `max_total_bytes`, `max_work`, `scan_window_bytes` and
`max_matcher_bytes`. Each value is a positive integer no larger than `i64::MAX`, and
`scan_window_bytes` must not exceed `max_memory_bytes`. Absent keys keep the effective
defaults (32 MiB memory, 1 GiB per file, 64 GiB total, 1 TiB work, 1 MiB scan window, 8 MiB
matchers). The call writes only those integers into `[package_hygiene]` and leaves
`forbidden_strings`, `deny_terms` and `allow` in place. A zero, a non-integer, or a window
larger than memory is `bad_settings` and writes nothing. The object also sets the
final-artifact audit's container options: `max_container_depth` (an integer from 0 to 16, default
3) and `strict_containers` (a boolean, default false; true refuses an artifact with an encrypted
entry or a container the tool cannot open). Both are written only when set away from their
defaults or already in the manifest, and `editor.project_settings_get` returns them with the
ceilings; the Project Settings packaging page shows them under the six numbers. `editor.project_settings_get`
returns the effective ceilings at `pages.package_hygiene`. The packaging page edits the same
six numbers; an unchanged drag does not write, and a hygiene edit does not stamp Android
packaging keys.

```json
{"method": "editor.project_settings_set", "params": {"package_hygiene": {"max_memory_bytes": 4096, "scan_window_bytes": 1024}}}
```

`editor.project_settings_set` also accepts `game` (ADR-13677), the Project Settings **Game ([game])** page for the
pause key and pause screen (`docs/formats/regia-toml-game.md`). The object may set `pause` (boolean, default `false`),
`pause_key` (physical key name or `"none"`, default `"Pause"`), `pause_gamepad` (gamepad button name or `"none"`,
default `"none"`), and `pause_screen` (`"default"`, `"none"`, or a `.ui.ron` asset path, default `"default"`). Only
these four keys are written into `[game]`; other keys in `[game]` (such as `[game.pause_policy]`) are preserved. An
unknown field, wrong type, or unknown `pause_gamepad` name returns `bad_settings` and writes nothing.
`editor.project_settings_get` returns the effective values at `pages.game`, and `reset_category: "game"` or
`reset_keys` resets them to their defaults.

```json
{"method": "editor.project_settings_set", "params": {"game": {"pause": true, "pause_key": "KeyP", "pause_gamepad": "Start", "pause_screen": "default"}}}
```

## Fuzz targets

`fuzz.targets` lists `editor.prefs`, `editor.keymap` and `editor.layout` (`source: "extension"`, round trip on). Each
parses its file, consumes it (validates every value; builds the dock for a layout) and re-encodes it. The editor's other
persisted files have targets too (ADR-7902): `editor.window_state`, `editor.inspector_pins`, `editor.profile`,
`editor.view_state`, `editor.snap_steps`, `editor.saved_searches` and `editor.theme` (saved themes). All of these files are frozen formats (`editor-prefs`, `editor-keymap`,
`editor-layout` and the others in `docs/formats/`), checked by `cargo xtask check-formats` and read by
`regia upgrade-project`.

## Errors

| Code | Meaning |
|---|---|
| `bad_query` | `query` is not a string |
| `bad_tab` | `tab` is not `settings` or `keymap` |
| `unknown_pref` | no preference has the key |
| `bad_pref_value` | `values` is missing or a value does not fit its preference (kind, range, choice) |
| `pref_owner_only` | `editor.prefs_set` named a preference only the owner sets (`code.editor_command`) |
| `prefs_parse`, `prefs_newer`, `prefs_io` | the preferences file does not parse, is from a newer editor, or cannot be read |
| `unknown_command` | no editor command has the id |
| `bad_binding` | `bindings` is malformed, a chord does not parse, or it is Ctrl+Shift+P |
| `bad_mode` | `mode` is not `merge` or `replace` |
| `bad_path` | `path` is missing or empty, or (`editor.keymap_export`) its file name does not end in `keymap.ron` |
| `path_outside_project` | `path` is outside the project and the temp directory, has `..`, or a symlink in it leads out (`data.path_reason` says which) |
| `keymap_parse`, `keymap_newer`, `keymap_io` | the keymap file does not parse, is from a newer editor, or cannot be read or written |
| `no_project` | the method needs an open project |
| `no_user_config` | `scope: "user"` in a world without per-user files |
| `bad_scope` | `scope` is not `project` or `user` |
| `no_layout` | the editor window has not drawn a layout yet |
| `unknown_panel` | `open` is not a panel id |
| `bad_layout_request` | `editor.layout_apply` was given nothing to do |
| `layout_parse`, `layout_newer`, `layout_invalid`, `layout_io` | the layout does not parse, is from a newer editor, is too deep or large or names no panel, or cannot be written |
| `project_settings_read` | `Regia.toml` cannot be read or parsed |
| `bad_settings` | a `project` field is unknown or of the wrong type, or `platforms`/`enabled` is malformed |
| `unknown_platform` | not one of `linux`, `windows`, `android`, `macos` |
| `bad_render_profile` | `render_profile` is not a render profile name |
| `project_settings_invalid` | the result would not save (bad default level, empty version, ...); nothing was written |
| `bad_input_edit` | `edits` is malformed, or an edit names an unknown or duplicate action, an unknown kind, context or index, or would leave an invalid trigger or modifier (see Project settings) |
| `bad_input_source` | `input` is not an input source in RON |
| `bad_input_modifiers`, `bad_input_triggers` | `modifiers` or `triggers` is not a RON list of modifiers or triggers |
| `input_config_read`, `input_config_write` | `config/input.ron` does not parse or cannot be read, or the write failed |

## Scoped shortcuts, lookup and presets

ADR-7767. Code: `regia_editor::editor_keymap` (scopes, `lookup`, `key_states`, presets), `command_palette::show` (the
dispatcher), `prefs_panel` (the Keymap tab).

**Scopes.** A user binding has a scope: `global` (the default, and every binding written before scopes), `viewport`,
`outliner`, `inspector`, `content`, `graph` (material, animation, procedural, behavior, state tree, conversation and VFX
canvases), `timeline` (sequence curves, shots, clips, montages, UI animation) or `text` (a text field has the keyboard).
The dispatcher tries the bindings of the focused panel's scope first, then the global ones; while a text field has the
keyboard only `text` bindings run (and F1). The same chord may be bound in two different non-global scopes: X in the
viewport and X in the timeline run different commands, each only with its panel focused. A chord moves only inside one
scope. `conflicts` reports a clash only inside one scope or against a global binding (each entry has `scope`). Two
built-in shortcuts never conflict (their panel arbitrates: W moves the gizmo, held with the right mouse button it
flies). The built-in shortcuts of the viewport's commands (camera, gizmo, framing, placement, collider handles) are in
the `viewport` scope and the outliner's in `outliner`; rebinding such a command with Set… or F2 keeps it in that scope.
Chords with more modifiers are tried first, so a global Shift+X is not taken by a scoped X.

**Safety keys.** Escape (stop play), Ctrl+S (save), Ctrl+Z (undo), Ctrl+Shift+Z and Ctrl+Y (redo) are global: binding
one with a non-global scope is refused with `shortcut_safety_key`, so no panel can take them away.

`editor.keymap_bind { bindings, scope? }` binds every chord of the call in `scope` (absent: `global`, as before);
`bad_scope` for an unknown scope. `editor.keymap_get` adds `scope` to each command (the user binding's, or the built-in
shortcut's), `scopes` (every name) and `active_preset`.

`editor.keymap_lookup { chord }` returns `{ keys, commands: [{ id, title, scope, user }], fixed, conflict }`: every
command the chord runs in any scope (user bindings, and built-in shortcuts the user did not move), the fixed and safety
keys on it, and whether two uses collide. Read-only. The Keymap tab's **Press a key…** button does the same from the
keyboard (the next press is captured before any shortcut runs; Escape cancels; the capture ends when the Keymap tab is
no longer shown), and **Keyboard map** draws a keyboard
whose keys are colored bound, unbound or conflict for the chosen Ctrl, Shift and Alt layer; activating a key lists its
commands. Every key and button is a focusable widget (Tab, then Enter or Space).

**Presets.** Named keymaps are files `<user config>/regia/keymaps/<name>.editor_keymap.ron` in the keymap file's version 1
shape, plus two built-ins: `Default` (no user shortcuts) and `Laptop` (Drop to floor moves from End to Alt+Down in the
viewport, and the Outliner's Delete also answers Backspace). The view keys are not keymap commands (egui reports numpad
digits as the main-row digit keys), so the preset file moves none; applying `Laptop` instead selects the `numpad`
viewport navigation preset (`camera.navigation_preset`: the number row as a keypad, 5 front, 8 top, 2 bottom, 6 and 4
the sides, 0 perspective, Alt for the opposite view) for the session, and applying `Default` puts the preference's
preset back; a user preset leaves navigation alone. Applying a preset replaces the keymap at once (no restart) and the editor then saves
it as the user's keymap.

- `editor.keymap_preset_list` returns `{ presets: [{ name, builtin, path }], dir, active }`. Read-only. `active` (and
  `editor.keymap_get`'s `active_preset`) names the preset applied or saved last while the keymap still holds what it
  set; after a rebind, reset or import it is `null` (a custom keymap).
- `editor.keymap_preset_apply { name }` adds `applied` and `problems`; `preset_unknown` for no such preset. Mutating.
- `editor.keymap_preset_save { name }` adds `saved_to`; `preset_name` for a name that is not 1 to 64 letters, digits,
  spaces, `-` or `_`, `preset_builtin` for `Default` or `Laptop`, `no_user_config` without per-user files. Mutating.

A scoped binding's key in the file is `"<scope>:<command id>"`; the version stays 1, and an older editor keeps such a key
as an unknown command and writes it back unchanged:

```ron
(
    format_version: 1,
    bindings: { "viewport:view.toggle_grid": "X", "timeline:view.toggle_labels": "X", "window.preferences": "Ctrl+Comma" },
)
```

Reading drops a safety key bound in a scope (`safety_key` problem) and keeps a key with an unknown scope as an unknown
command. Extension commands (when extensions register commands) bind through the same scope and safety rules.

```json
{"method": "editor.keymap_bind", "params": {"bindings": {"view.toggle_grid": "X"}, "scope": "viewport"}}
```

## Settings window

Edit ▸ Preferences… opens one Settings window with three tabs, **Preferences**, **Keymap** and **Project Settings**, and
one search box: the Preferences tab says how many project settings match and the Project Settings tab how many
preferences match, each with a button to switch. Project Settings lists every `Regia.toml` key (tables flattened to dotted
keys) that matches, with its value; **Open Project Settings** opens the editing panel. A preference that differs from
its default shows a dot and a bold label, with **Reset** beside it; a category with a changed value has **Reset
category**. **Export preferences…** and **Import preferences…** write and read a file in the `editor_prefs.ron` shape;
**Import replaces** picks replace over merge (for the keymap's Import too).

- `editor.prefs_reset { category }` resets one category (`Appearance`, `Camera`, ...; case-insensitive) and adds
  `category`; `unknown_category` otherwise. `keys` and no argument work as before.
- `editor.prefs_export { path }` writes the preferences; the file name must end in `prefs.ron` (`my.prefs.ron`), else
  `bad_path`; the path follows the keymap export's rule. Returns `{ path, values }`. Mutating.
- `editor.prefs_import { path | text, mode?, dry_run? }` merges (default) or replaces; adds `import: { applied, changed,
  skipped_owner_only, diagnostics, dry_run }`. An agent import never changes `code.editor_command` (it stays as it was and
  is listed in `skipped_owner_only`). Mutating.
- `editor.prefs_panel { tab: "project" }` shows the Project Settings tab; the result adds `project_matches` (the
  `Regia.toml` keys the search matches).

## Tooltips and contextual help

ADR-7767. Code: `regia_editor::tooltips` (`RichTooltip`), `about` (contextual help).

Registered menu items (including File, Create, Edit and View), palette entries, Keymap rows and preferences show one tooltip shape: the
name, what it does, the default value, the shortcut (with its scope when not global) and the agent route (an
`editor.command { run }` id, an agent method, `editor.prefs_set`, or for an Inspector field the `editor.set_property`
path). `tooltips::field_doc` and `tooltips::field_default` read a component field's doc comment and default for the
Inspector's field rows.

**F1** (`help.context`, rebindable) opens the book page of the focused panel; over an Inspector field it opens the agent
page section whose heading names the field's component, when one exists. Every panel has a page (an extension's panel
documents itself). Keyboard focus on a field label also supplies its context. Moving away clears
the hover context; the rendered HTML book opens with the section anchor, while a Markdown-only
installation opens the source page. An Inspector component header's **? Manual** button (and the header's context menu
item) opens the same section for that component.

`editor.help_context { panel?, field?, open? }` returns `{ panel, page, anchor, path, fragment, agent_page, queued }`:
`panel` is a panel id (default the focused one), `field` is `{ component, path }`, `anchor` is the heading anchor on the
page, `path` is the local file (the rendered page, else the generated one-file manual, else the page's Markdown; null
without a local book), `fragment` is the URL fragment the viewer scrolls to (the section anchor on a rendered page;
`p-<page>--<anchor>` or `p-<page>` in the one-file manual, where `<page>` is the page path without `.md` and with `/`
as `-`; null for Markdown) and `open: true` opens it on the next frame. `unknown_panel`, `help_no_page`
(an extension's panel), `bad_field` (no `component`). Mutating (it can open a viewer).

```json
{"method": "editor.help_context", "params": {"panel": "content"}}
```

### Errors of scopes, presets, settings and help

| Code | Meaning |
|---|---|
| `shortcut_safety_key` | a safety key (Escape, Ctrl+S, Ctrl+Z, Ctrl+Shift+Z, Ctrl+Y) was bound with a non-global scope |
| `bad_scope` | (`editor.keymap_bind`) `scope` is not a shortcut scope name |
| `preset_name`, `preset_builtin`, `preset_unknown` | a bad preset name, a built-in preset's name for a save, no such preset |
| `unknown_category` | `editor.prefs_reset { category }` names no preference category |
| `bad_tab` | (`editor.prefs_panel`) `tab` is not `settings`, `keymap` or `project` |
| `help_no_page`, `bad_field` | the panel has no book page (an extension's panel); `field` has no `component` |
| `identity_reset_unconfirmed` | (`editor.project_settings_set`) `reset_keys` names `project.name` or `project.id` without `confirm_identity: true`; nothing was written |

## Project defaults and revert (ADR-8196)

The Project Settings tab in Settings marks a differing value with a dot and a bold label.
**Revert** resets that key; **Reset project**, **Reset content**, or **Reset platforms.android**
resets all documented keys in that category, including keys hidden by the search. Tab reaches
these buttons and Enter activates them. Each operation saves immediately and creates one undo
step. Undo restores the exact previous manifest bytes, including comments; Redo reapplies the edit.
These operations do not dirty the open level.

Both `editor.project_settings_get` and `editor.project_settings_set` add `settings`, an array of
`{ key, value, default, changed, resettable }`. Values and concrete defaults are TOML text.
`default: "(unset)"` means remove the override and use engine behavior. Unknown defaults have
`default: null`, `changed: null`, `resettable: false` and are preserved by category reset.
`editor.prefs_get` adds `changed` (the inverse of `is_default`) to each existing preference row.

| Key | Default source |
|---|---|
| `project.version` | Fresh project: `"0.1.0"` |
| `project.build_number` | Fresh project: `1` |
| `project.organization`, `project.startup_level` | Documented empty/unset value: `""` |
| `content.base_url`, `platforms.<os>.render_profile` | Remove the optional override |
| `platforms.android.{min_sdk, target_sdk, orientation, abis, permissions, cargo_package, keystore, keystore_password, key_alias, key_password, icon, adaptive_icon_foreground}`, `platforms.linux.formats` | Remove the key: `regia package` then uses its own default (ADR-10217 (4)) |
| `project.name` | Identity: the project folder's name (what `regia new` writes) |
| `project.id` | Identity: `com.regiaengine.<crate name of project.name>` (what `regia new` writes) |
| `platforms.targets` | Every target (`["linux", "windows", "android", "macos"]`) |
| `extensions.*` (the `[extensions]` table: `enabled`, `settings.<extension>.<key>`) | Remove the key: the extension loader or the extension applies its own default |
| Other manifest keys (a top-level table no one documents, a key nothing reads) | No known default; never reset automatically |

Each row also has `default_policy`: `value` (a concrete default), `unset` (Reset removes the key), `identity` (a
derived default; a reset must be confirmed) or `unknown` (no default is known). The identity keys name the project to
stores, saves and connected players, so `reset_keys` naming `project.name` or `project.id` also needs
`confirm_identity: true` (else `identity_reset_unconfirmed`, nothing written), a category reset skips them, and the
Settings window's **Revert** on either row asks first (**Reset** / **Cancel**). Resetting both takes the id from the
reset name.

`platforms.targets` is a derived row, the modeled targets whose `[platforms.<os>]` table exists, in that order. Its
reset adds the missing tables (an empty table takes the packager's defaults) and keeps every present one with its keys;
removing a target stays the Platforms page's toggle (`set_platform_target`).

`editor.project_settings_set` accepts `reset_keys: ["project.version"]` or
`reset_category: "project"` (or `extensions.settings.<extension>`), exclusively, and `confirm_identity` with
`reset_keys`. Existing `save: false` validates and previews without
writing or recording undo. Explicit edits, if supplied too, apply after the reset. An unknown
reset key or a malformed reset selector returns the existing `bad_settings` error without
writing anything. All saved changes through this method now use the same single undo step.

```json
{"method":"editor.project_settings_set","params":{"reset_keys":["project.version"]}}
{"method":"editor.project_settings_set","params":{"reset_category":"platforms.android"}}
{"method":"editor.project_settings_set","params":{"reset_keys":["project.id"],"confirm_identity":true}}
{"method":"editor.project_settings_set","params":{"reset_keys":["platforms.targets","extensions.enabled"]}}
```

## Motion and density

The editor follows the brand's interaction rules (BRAND-GUIDE section 9, ADR-8705; `regia_editor::brand_motion`).
Four preferences steer them, set and read like any other: `appearance.reduced_motion`, `appearance.density`,
`appearance.tooltip_delay` and `appearance.overlay_blur`.

- **Instant state changes.** Hover, press, selection, toggles, tabs and collapsing sections change in the frame
  of the input (egui's `animation_time` is 0).
- **Only overlays fade**, 100 ms linear: windows, popups, menus and tooltips opened by the pointer (a press or
  release within 0.5 s before the overlay appears). An overlay opened from the keyboard, by an agent call or a
  program, or open at start-up appears at full opacity in its first frame; so does every overlay under
  `appearance.reduced_motion`. A tooltip within 0.4 s of the previous one shows at once; the first waits for
  `appearance.tooltip_delay`: `short` 0.25 s, `normal` 0.5 s (default), `long` 1.5 s. `off` shows no hover tooltip
  at all, enabled or disabled control, and no quick follow-up either. The change applies in the next frame, with
  no restart.
  Agents never need to wait for a fade: what they open is opaque at once. A menu or popup closed by a pointer
  click fades out over 100 ms on a paint-only layer (ADR-12877); every other close is instant, and nothing fades
  under `appearance.reduced_motion`. `editor.overlay_motion` reports the fades
  ([Editor motion: overlay fades](editor-motion.md)).
- **Optional backdrop blur.** With `appearance.overlay_blur` on, overlays in the main window get a translucent
  fill over an 8-point blur of the editor behind them; the blur fades with the overlay and is off under
  `appearance.reduced_motion` ([Editor motion: backdrop blur](editor-motion.md#backdrop-blur), ADR-12879).
- **Waiting is quiet.** Pending work shows the braille spinner `⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏` (80 ms a frame) only after
  300 ms; before that its cell is reserved. Indeterminate progress is a 25 % block that steps across in four
  300 ms jumps. Under reduced motion the spinner is `…` and the block is parked. A pending action is locked
  (for example the Content Browser's Import… while an import runs).
- **Density.** `compact` (default): every egui control is at least 24 points tall; `comfortable`: 44. No text
  style is under 12 points at text scale 1.
- **Status is glyph and words**: `✓` ok, `→` info, `✦` feature, `⚠` warning, `✗` error, always followed by text.
  The glyphs and the spinner draw in the brand faces (JetBrains Mono and PXX Glyphs).

```json
{"method": "editor.prefs_set", "params": {"values": {"appearance.reduced_motion": true, "appearance.density": "compact"}}}
{"method": "editor.prefs_get", "params": {"query": "appearance."}}
```

An unknown density is refused with `bad_pref_value` and changes nothing; so is an unknown tooltip delay (for example `"forever"`):

```json
{"method": "editor.prefs_set", "params": {"values": {"appearance.tooltip_delay": "forever"}}}
```

## Basic and advanced preferences

ADR-13317. Code: `regia_editor::editor_prefs` (`PrefDef::tier`, `PrefTier`, `EditorPreferences::listed`),
`prefs_panel`.

Every preference is tagged `basic` or `advanced`. The Preferences tab lists the basic ones; the **Show advanced**
checkbox at the top of the tab lists the advanced ones too, each with an "advanced" badge. A search lists every
preference it matches whatever the checkbox says, so typing a key, a label or a word of the description always finds
it; the search also matches the tier name (`advanced` lists every advanced preference). The checkbox is view state: it
is not saved and is not on the undo stack.

- `editor.prefs_get` adds `tier` (`"basic"` or `"advanced"`) to each preference row.
- `editor.prefs_panel { advanced? }` sets the checkbox (`true` lists the advanced preferences); the result adds
  `show_advanced` and `listed` (the keys the tab lists for the search and the checkbox). `bad_advanced` when it is not
  a boolean.

```json
{"method": "editor.prefs_panel", "params": {"tab": "settings", "advanced": true}}
```

## Shortcuts by key position

This section covers `keymap.physical_keys`, which moves every shortcut and is off by default. Letter shortcuts without
Ctrl or Cmd go by position on their own (`keymap.letter_positions`, on by default): see
[Keyboard layouts, mouse shortcuts and object jump](keyboard-and-palette.md).

ADR-13317. Code: `regia_editor::editor_keymap` (`PHYSICAL_KEYS_PREF`, `press_key`, `recorded_chord`, `press_fires`,
`take_key_press`, `consume_chord`), `command_palette` (the dispatcher and F2 capture), `prefs_panel` (Set… and Press a
key…).

| Key | Kind | Default | Does |
|---|---|---|---|
| `keymap.physical_keys` | bool (advanced) | false | shortcuts match the key's position instead of the character the keyboard layout prints on it |
| `radial_menu.mouse_button` | choice (`none`, `middle`, `extra1`, `extra2`, `secondary`) (basic) | `none` | mouse button held to open the radial menu (release to invoke the highlighted command; see [Editor NICE parity](editor-nice-parity.md)) |
| `radial_menu.favorites` | text (basic) | `""` | comma-separated command ids (2 to 12) shown on the radial menu; empty uses the six defaults |

With `keymap.physical_keys` on, a key press stands for the key at the same position on a US layout: the windowing
system reports that position from the key's scan code. Recording a shortcut (Set…, F2 in the palette, Press a key…)
stores the position's key, and every keymap shortcut fires when the key at that position is pressed, so a binding made
on an AZERTY keyboard (the key printed A, at the position of a US Q) is stored as `Q` and fires on the same key on a
QWERTY keyboard. The keymap file keeps its shape. With the setting off (the default) Ctrl and Cmd shortcuts follow the
characters the layout prints, and plain letters follow `keymap.letter_positions`. When the windowing system reports no position for a key, the printed key is used.

The primary modifier follows the platform without a setting: a chord's `Ctrl` is Ctrl on Linux and Windows and Cmd on
macOS, and the file spells it `Ctrl` on every platform, so a keymap made on one platform fires on the same keys on the
other.

Panel-local keys that are not keymap commands (a text field's own editing keys, a canvas's built-in keys) are not
moved by this setting; their plain letters follow `keymap.letter_positions`.

`editor.keymap_match { press, position?, physical?, letter_positions?, os? }` answers what a key press records and runs without a
keyboard: `press` is the chord the layout produced (`"Ctrl+Shift+A"`), `position` the key at the same position on a US
layout (`"Q"`), `physical` the setting to use (default: `keymap.physical_keys`) and `os` `"macos"` or `"other"`
(`"linux"` and `"windows"` read as `"other"`; default: this machine), which decides whether the chord's `Ctrl` is held
as Cmd or Ctrl. It returns `{ physical_keys, letter_positions, recorded, label, fires: [{ id, scope, user }] }`: the
chord the shortcut editor would store, the same chord with the key the user's layout prints, and every command the
press runs in any scope. Read-only.

```json
{"method": "editor.keymap_match", "params": {"press": "Ctrl+Shift+A", "position": "Q", "physical": true, "os": "macos"}}
```

## Tab appearance

ADR-13317. Code: `regia_editor::tab_appearance`, `shell` (the dock's tab viewer).

| Key | Kind | Default | Does |
|---|---|---|---|
| `layout.tab_tint_by_kind` | bool | false | tint each dock tab by the kind of asset its panel edits: the tab's outline and a light fill take the kind's color from the theme's categorical palette (`data_kinds`); the text keeps its color |
| `layout.tab_close_button` | choice `always`, `active`, `never` | `always` | which tabs show a close button: every tab, only the active tab of each group, or none |
| `layout.tab_label` | choice `text`, `icon`, `both` | `text` | tab labels show the panel name, its icon, or the icon then the name; a panel without an icon shows its name |

The three settings are basic and apply on the next frame, in the main window and in floated OS windows. They are
preferences, so they are not on the undo stack.

Kinds and their tint: `audio`, `animation`, `terrain`, `logic`, `interface`, `effects`, `material` and `data` each
have a tint and an icon; `level` panels (viewport, outliner, details, world settings and the like) have an icon and
keep the theme's tab colors, and `tool` panels (logs, profilers, settings and the like) keep the theme's colors and have no icon. With an
icon-only label the panel name is the tab's hover text and its accessible name.

`never` hides the close buttons on the tabs; the dock's close-all and window-close buttons stay, so a tab group or
a floated window can still be closed. Under `active`, a middle click still closes an inactive tab.

`editor.tab_appearance { panels? }` returns `{ tint_by_kind, close_buttons, label, tabs: [{ panel, kind, title, name,
close_active, close_inactive, tint_slot }] }`: the settings, and per tab the label it shows (`title`), the panel's name,
whether it shows a close button when it is the active tab and when it is not, and its tint slot in the theme's
`data_kinds` palette (`null` when tinting is off or the panel has no tint). `panels` is a list of panel ids; without it every open tab is
reported. Read-only. Change the settings with `editor.prefs_set`.

```json
{"method": "editor.prefs_set", "params": {"values": {"layout.tab_label": "both", "layout.tab_close_button": "active", "layout.tab_tint_by_kind": true}}}
{"method": "editor.tab_appearance", "params": {"panels": ["material", "output_log"]}}
```

### Errors of tiers, key positions and tabs

| Code | Meaning |
|---|---|
| `bad_advanced` | (`editor.prefs_panel`) `advanced` is not a boolean |
| `bad_binding` | (`editor.keymap_match`) `press` is not a key chord |
| `bad_key` | (`editor.keymap_match`) `position` is not a key name |
| `bad_os` | (`editor.keymap_match`) `os` is not `macos`, `mac`, `other`, `linux` or `windows` |
| `bad_panels` | (`editor.tab_appearance`) `panels` is not an array |
| `unknown_panel` | (`editor.tab_appearance`) an entry of `panels` is not a panel id |

Physical matching also applies to extension command shortcuts and held viewport bindings (camera flight, vertex
snapping, pivot offset and lasso). Holds survive frames without key repeats, clear on release or focus loss, and
stay local to the egui viewport. `editor.keymap_match` includes matching extension commands with global scope and
their user-binding flag. Fixed safety shortcuts and panel-local text editing retain their existing behavior.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.keymap_export {"path": "<path>"}
editor.keymap_get
editor.keymap_import {"mode": "merge"}
editor.keymap_lookup {"chord": "<chord>"}
editor.keymap_preset_apply {"name": "<name>"}
editor.keymap_preset_list
editor.keymap_preset_save {"name": "<name>"}
editor.keymap_reset
editor.layout_get
editor.layout_reset
editor.layout_save {"scope": "project"}
editor.prefs_export {"path": "<path>"}
editor.prefs_import {"mode": "merge"}
editor.prefs_panel {"tab": "settings"}
editor.prefs_reset
editor.project_settings_get
```
