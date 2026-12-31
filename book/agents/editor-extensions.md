# Editor extensions: panels, commands, settings, viewport tools and hooks (`editor.extension_*`)

ADR-9850, ADR-7791, ADR-13147, ADR-14939. Code: `regia_editor::extension::{actions, context, settings, viewport_tools, hooks, loc_sources,
new_dialog, presets, browser, document_hooks}`. Spec: `docs/specs/57-plugin-extension-api.md` § 3.3
item 3, § 5.1. Enabling, granting and reloading extensions is on the [Extensions](plugins.md) page.

An editor extension (a `[[code]]` entry with `audience = ["editor"]`) registers its editor UI through
`regia_editor::extension::ToolExtensionContext`, which wraps the `ExtensionContext` its `build` receives:

| Call | Adds | Registration kind |
|---|---|---|
| `register_editor_panel(PanelDesc { id, title_key, dock_region, draw })` | a dockable tab | `editor_panel` |
| `register_editor_action(ActionDesc { id, title, menu, toolbar, run })` | an entry in the menu bar's **Extensions** menu (in the submenu `menu`, or at the top level when empty) and, with `toolbar: true`, a button on the play toolbar | `editor_action` |
| `register_asset_tool(AssetToolDesc { id, title, suffixes, run })` | a tool for project assets whose file name ends in one of `suffixes` (case-insensitive), in the content browser's context menu of such a file | `asset_tool` |
| `register_inspector(InspectorCustomization { .. })` | a widget for one reflected type | `inspector` |
| `register_viewport_tool(ViewportToolDesc { id, title, icon, handles, drag })` | an entry in the viewport's **Tools** menu; while active, its handles in every viewport pane, each drag one undo step | `viewport_tool` |
| `register_overlay(OverlayDesc { id, title, corner, draw })` | a small panel over each viewport pane, in a corner; shown or hidden from the **Tools** menu | `overlay` |
| `register_setting(SettingDesc { key, title, description, scope, default, min, max, choices })` | a typed setting under the extension's name in **Preferences** (user scope) or **Project Settings** (project scope) | `editor_setting` |
| `register_build_hook(BuildHookDesc { id, title, stage, run })` | a before-cook, after-package or before-launch hook | `build_hook` |
| `register_workspace(WorkspaceDesc { id, title, layout, mode })` | a task workspace in the switcher with an extension mark (ADR-8197) | `editor_workspace` |
| `register_loc_gather_source(LocGatherSourceDesc { id, title, suffixes, scan })` | a localization gather source for the extension's own file format: gather passes each project file whose name ends in one of `suffixes` to `scan`, and its keys reach each locale's `gathered.ftl` (ADR-13147) | `loc_gather_source` |
| `register_asset_validator(Box<dyn Validator>)` | an asset check with a project switch; findings appear in Problems (ADR-13370) | `asset_validator` |
| `register_browser_column(BrowserColumnDesc { id, title, width, value })` | a Content Browser list column after the built-in ones; `value` gets each shown asset's project-relative path and answers a `BrowserCell` (text, number or icon). The column menu (right-click a header) hides and shows it (ADR-14939) | `browser_column` |
| `register_browser_badge(BrowserBadgeDesc { id, title, badge })` | a state badge on the Content Browser's tiles and at the end of each list row's name; `badge` answers a `BrowserBadge { icon, tint, tooltip }` or nothing. A tile shows at most two extension badges (ADR-14939) | `browser_badge` |
| `register_browser_drop_handler(BrowserDropHandlerDesc { id, title, suffixes, drop })` | an import for OS file kinds the editor does not import itself: files dropped on the Content Browser (or passed to `editor.import_files`) whose extension is in `suffixes` go to `drop` with the target folder. Needs the `asset_importer` capability instead of `editor_panel`. Built-in file kinds are refused; when two extensions name the same kind, the first registered takes it (ADR-14939) | `browser_drop_handler` |
| `register_browser_source_root(BrowserSourceRootDesc { id, title, path })` | a read-only folder outside the project the extension lists for the Content Browser (`path` absolute) (ADR-14939) | `browser_source_root` |
| `register_document_hook(DocumentHookDesc { id, title, flush, unsaved, save_state, restore_state })` | document lifecycle hooks: `flush` runs before every level save, `unsaved` is asked whenever the editor lists unsaved documents (Save All, closing the editor), `save_state` and `restore_state` keep per-level extension state. At least one callback (ADR-14939) | `document_hook` |

An extension that registers an inspector for a type may also call
`register_field_labels(type_path, vec!["field".into(), "nested.field".into()])` (up to `MAX_FIELD_LABELS`, 256 paths)
to list the reflected fields its widget shows. The Inspector's search, **Modified only**, **Differs only** and Pin to
top then work on that type: while a filter is on, or a field is pinned, the listed fields draw as reflected rows (the
widget draws again once the filters are off). Only the extension that owns the type's inspector may list its fields
(`RegistrationConflict` otherwise); an empty list or an empty path is refused (`Invalid`). The list is owned like the
other registrations, so a reload or a disable removes it. A type without a list keeps its widget and is hidden by
the filters.

Every id is `<extension id>.<name>`. All of them except `register_browser_drop_handler` need the
`editor_panel` capability: request it in
`regia-plugin.toml` and grant it in the project's `Regia.toml` (`[extensions.grants] my_ext = ["editor_panel"]`). The
drop handler claims `asset_importer` instead (see its row). The
registrations are owned by the extension: `plugin.info` lists them by kind, and a reload or a disable removes them.
An action's `run` returns `Ok(status line)` or `Err(message)`; an asset tool's `run` gets the project-relative path and
the file and returns `Ok(json)` or `Err(message)`. A panic in either is caught and reported as the `*_failed` code; the
editor keeps running. `editor.command { run: "<action id>" }` (and the command palette) runs an action as well.

## Commands and shortcuts (ADR-7791)

An action is also a command. `ActionDesc::new(id, title, run)` fills the rest with defaults; set the others with struct
update syntax:

<!-- ignore-reason: a fragment of an extension's `build`; the compiled examples are extensions/hello_panel/src/hello.rs and crates/regia_editor/tests/extension_points.rs -->
```rust,ignore
editor.register_editor_action(ActionDesc {
    category: "Terrain".into(),        // the palette's group; empty: the extension's display name
    shortcut: "Ctrl+Alt+G".into(),     // a default; the user rebinds it in Preferences ▸ Keymap
    places: vec![ActionPlace::Outliner],
    enabled_when: Some(SelectionPredicate { components: vec!["Name".into()], min_count: 1, ..Default::default() }),
    ..ActionDesc::new("my_ext.mark", "Mark", Arc::new(mark))
})?;
```

- The command palette lists it as `category: title` with its shortcut; `editor.command { run }` runs it by id.
- The shortcut uses the Keymap's spelling (`Ctrl` is Cmd on macOS). A default that a built-in command (its built-in or
  user shortcut), a fixed editor key (Ctrl+Y, Ctrl+Shift+P) or an earlier extension action (by id) already has is a
  **conflict**: it never runs, and `editor.extension_ui` lists it under `shortcut_conflicts`. A shortcut that does not
  parse refuses the registration (`manifest_invalid`).
- **Preferences ▸ Keymap ▸ Extension commands** lists every extension command with a chord field (type `Ctrl+Alt+H`),
  **Set**, **Clear** and **Default**, and its conflict. Binding a taken chord is refused. User chords are saved in
  `editor_keymap.ron` with the built-in ones (a cleared one as `""`); the file already keeps ids it does not know, so
  this is no format change.
- **F2 in the command palette** rebinds an extension command as it does a built-in one (KI-ED-115, ADR-10216): the next
  chord becomes its shortcut, Escape clears it, and a chord that is taken is refused with the holder named in the status
  line. Menu rows (`menu:...`) have no shortcut to set.

## Selection predicates and context menus (ADR-7791)

`places` adds the action to the **Outliner** row menu, the viewport's **Tools** menu (`Viewport`) or a **Content
Browser** asset's menu. `visible_when` hides the entry and `enabled_when` greys it out unless a `SelectionPredicate`
holds; every part must hold and an empty part holds:

| Field | Holds when |
|---|---|
| `kinds` | the selection holds only these kinds (`Entity`, `Asset`) |
| `components` | every selected entity has these components (short type name, case-insensitive, as the Outliner's `type:` search) |
| `asset_suffixes` | every selected asset ends with one of these (case-insensitive) |
| `min_count`, `max_count` | the number of selected entities plus assets is in range |

The Extensions menu, the toolbar, the palette, shortcuts, the Outliner and the viewport use the level selection; a
Content Browser entry uses the asset it was opened on. Before it runs an action the editor inserts that selection as the
`MenuSelection` resource, so the callback reads what it acts on. An action that does not apply answers
`extension_action_disabled`.

## Settings (ADR-7791)

A `SettingDesc`'s `default` (`PrefValue::Bool`, `Int`, `Float` or `Text`) is its type; `min`/`max` bound numbers and
`choices` limits text. The setting shows under the extension's display name with a widget for its type and a **Reset**
button: user scope in **Preferences** (searchable with the built-in preferences), project scope in **Project Settings**.
Read it with `regia_editor::extension::settings::get(world, key)`. A user value is kept in `editor_prefs.ron` as
`extension.<key>`; a project value is written to `Regia.toml` as `[extensions.settings.<ext>] <name> = value`, the table
`ExtensionContext::settings::<T>()` reads at build time.

## Asset validators (ADR-13370)

`ToolExtensionContext::register_asset_validator(Box<dyn Validator>)` adds a validator (the trait and its types are
re-exported from `regia_editor::extension::validators`). Its `name()` is `<extension id>.<name>`, `name` being lowercase
ASCII letters, digits and `_`. The editor runs it with the built-in validators on every run: after a save, on demand
(the Content Browser's Validate, the Problems panel's Re-run, `editor.problems_panel { run }`, `editor.asset_validate`)
and before a commit. Its findings fill the Problems panel under its name, and a finding without a code takes that name.

Each validator gets a project switch: the setting `<extension id>.validate_<name>` (a checkbox, on by default) in
**Project Settings** under the extension's name, stored in `Regia.toml` as `[extensions.settings.<ext>]
validate_<name> = false`. A validator switched off is left out of every run. A disabled or reloading extension's
validator is out too. Switching is a project setting, not an undo step.

## Viewport tools and overlays (ADR-7791)

A tool's `handles(&World)` returns the handles to show (`regia_editor::handles::Handle`: points, arrows, dials), drawn and
dragged by the same handle code as the collider grips. Its `drag(&mut World, &ToolDrag)` gets `Begin`, `Drag` per move
and `End` with the handle index, position, step and total movement; it previews on the world as the drag goes and, on
`End`, answers the `EditorCommand` of the whole drag (already applied). The editor pushes that command on the undo
stack without applying it again: one drag is one undo step. The viewport offers a press to the tool only after the
gizmo and the built-in grips (one owner per press, ADR-7674). Handles also move from the keyboard (KI-ED-115, ADR-10216):
while the pointer is over the pane and no text field has the keyboard, `[` and `]` pick the previous and next handle, the
arrow keys move it on the ground plane (Left/Right -X/+X, Up/Down -Z/+Z) and Page Up / Page Down along Y, 0.1 m a press
(Shift 1 m, Alt 0.01 m). Each press is one `Begin`/`Drag`/`End` and so one undo step; an arrow handle moves along its axis
only, a plane handle within its plane, and a dial has no nudge. An overlay's `draw` is a panel callback drawn in a frame
in its `corner` of each viewport pane (not in the game view).

## Localization gather sources (ADR-13147)

An extension whose assets keep player-facing text in a format of its own (a quest script, a dialogue table) registers a
`LocGatherSourceDesc`: its `suffixes` (each starts with `.`, 2 to 32 ASCII letters, digits, `.`, `_` and `-`; not `.ron`,
`.rs` or `.ftl` alone, though a longer ending such as `.dlg.ron` is allowed) and `scan`, a function from a file's text to
each localization key in it with its 1-based line. The Localization panel's **Gather** (and `editor.loc_gather`) and
**Find usages** (and `editor.loc_usages`) pass every matching project file to the scanner, so its keys land in each
locale's `gathered.ftl` beside the built-in `.ron`, `.rs`, conversation and dialogue keys. A file that matches a source
is read by that source in place of the built-in `.ron` scan; when two suffixes match, the longest wins. The scanner runs
on the thread that gathers, never per frame. A disabled or reloaded extension's source stops applying at once.

## New extension form (ADR-13147)

The Extensions panel's **New extension…** button opens a form with **Id**, **Display name**, **Kind** (code or content)
and **Folder**. Each field is checked as it is typed and its problem is shown under it; **Create** stays disabled until
there is none. Create writes the files `regia plugin new` writes (the same scaffold code): `<folder>/<id>/regia_extension.toml`
plus `Cargo.toml` (its own workspace, with the project's engine and [patch table](../user-guide/project-structure.md#root-patch-table)),
the project's `Cargo.lock` and `src/lib.rs` for code, or an empty `content/` for content. The new extension is discovered at
once and selected in the panel, listed as `available`; **Enable** (or `plugin.enable`) loads it. A content extension
is active straight away; a code extension still needs its library built (`regia plugin build`).

The id is 2 to 32 of `a`-`z`, `0`-`9` and `_`, starting with a letter, not reserved (`regia`, `editor`, `agent` and the
other method namespaces) and not taken by a project extension. The folder is a project-relative folder extensions are
found in (`extensions`, or an `[extensions] extension_paths` entry) or a folder inside one; the default is
`extensions`.

## Setting presets (ADR-13147)

Under each extension's settings in **Preferences** (user scope) and **Project Settings** (project scope) a **Presets**
row saves the current values under a name (1 to 40 letters, digits, spaces, `_` and `-`; a preset of the same name is
replaced) and applies or deletes a saved one. A preset keeps every setting the extension declares in that scope, so a
viewport tool's brush size and falloff can be switched as one. User presets are offered in every project; project
presets only in the project they were saved in. Both are kept in `editor_prefs.ron` (as `extension_preset.*` keys),
so they survive a restart; project presets are kept per user, not in the project. Applying sets each value as
`editor.extension_settings` does; a setting the extension no longer declares, or a value it now refuses, is skipped
and reported. Presets are settings, not document edits: they are not on the undo stack.

## Build and launch hooks (ADR-7791)

A hook's `run(&HookInput, &mut HookOutput)` gets the stage, project, target, profile and (after a package) the output
folder. It may push log lines, push files (`(relative path, bytes)`: project-relative before the cook and the launch,
output-relative after a package; a path leaving the folder aborts) and return `Err(message)` to abort. Hooks of a stage
run in id order; the first abort stops the stage; a panic aborts with a message.

| Stage | Runs | An abort |
|---|---|---|
| `before_cook` | when File ▸ Package for platform (or `editor.package_start`) starts, before the CLI cooks | refuses the run: `package_hook_aborted`; the log lines open the job's log |
| `after_package` | once, when the editor sees a successful package run finished (not a dry run) | turns its result into `ok: false, code: package_hook_aborted` (Package dialog, `editor.package_status`) |
| `before_launch` | when `editor.launch` (or the Launch bar) starts | refuses: `launch_hook_aborted`, the hook's lines in `log_tail` |

## Where extensions are found

`<project>/extensions/` (and the project's workspace members and `extension_paths`) first, then the engine's
`<engine>/extensions/`. A project extension with the id of an engine extension **overrides** it: `plugin.list` shows
only the project copy, and `plugin.info` of that id lists the info diagnostic `extension_overridden` naming both paths.
The editor finds the engine directory in `REGIA_ENGINE_DIR`, else uses the checkout around its executable (a
`target/<profile>/` build inside a checkout; debug builds also fall back to the checkout they were compiled in, ADR-10544).

A game's development run (`ExtensionPlugin::for_game` and the agent host's `plugin.*` methods) discovers the
engine's extensions as the editor does (KI-ED-116, ADR-13370). It finds the engine in `REGIA_ENGINE_DIR`, else through
the project's Cargo manifests (`Cargo.toml`, `game/Cargo.toml`, `launcher/Cargo.toml`): the engine whose
`crates/regia` the `regia` path dependency names. `plugin.list` lists them with their state and `plugin.info` their
path under `<engine>/extensions/`; a content-only engine extension the project enables mounts its content. A packaged
game has no engine directory and finds none: an extension a shipped game needs belongs in the project's `extensions/`
or in the game's link list. Engine code extensions must be in that linked set in a development run too; an
enabled manifest without linked code reports `manifest_not_linked`. `regia plugin sync` currently links project
extensions only.

The engine ships one example, `extensions/hello_panel` (a panel, a graph editor panel built on the shared graph canvas
kit, an action with a toolbar button, a line-count tool for `.ron` files, and the validator
`hello_panel.file_name_spaces`, a warning for a file name with a space; see
[Animation canvas layout](anim-canvas-layout.md#extension-graph-editors)). It is not enabled by default:

```toml
[extensions]
enabled = ["hello_panel"]
[extensions.grants]
hello_panel = ["editor_panel"]
```

## `editor.extension_ui`

Read-only, no params. What active extensions add to the editor:

```json
{ "panels": [{ "id": "hello_panel.greeting", "title": "Hello", "dock": "bottom", "owner": "hello_panel" },
              { "id": "hello_panel.graph", "title": "Hello graph", "dock": "center", "owner": "hello_panel" }],
  "actions": [{ "id": "hello_panel.say_hello", "title": "Say hello", "menu": "Hello", "toolbar": true, "owner": "hello_panel" }],
  "asset_tools": [{ "id": "hello_panel.line_count", "title": "Count lines", "suffixes": [".ron"], "owner": "hello_panel" }] }
```

`dock` is `left`, `right`, `bottom` or `center`. Each action also has `category`, `shortcut` (now, user or default),
`default_shortcut`, `places` (`outliner`, `viewport`, `content_browser`), `visible` and `enabled` for the level
selection, and its `visible_when`/`enabled_when` predicates (`{ kinds, components, asset_suffixes, min_count,
max_count }` or `null`). The answer also has `shortcut_conflicts: [{ id, keys, with }]` and
`hooks: [{ id, title, stage, owner }]` (`stage`: `before_cook`, `after_package`, `before_launch`).

## `editor.extension_action`

Mutating (`edit_scene`). `{ id }` runs the action exactly as the menu entry or toolbar button does, on the level
selection, and returns `{ id, owner, message }`. `{ id, assets: ["assets/a.ron"] }` runs it as its Content Browser entry
does, on those assets.

## `editor.extension_shortcut`

Mutating (`edit_scene`). `{ id, keys: "Ctrl+Alt+H" }` binds, `{ id, clear: true }` removes, `{ id, reset: true }` goes
back to the default, as the Keymap tab's rows do. Returns `{ id, shortcut, saved, conflicts }`; `saved` says whether the
keymap file was written (the editor binary has one; a headless editor keeps the binding for the session).

## `editor.extension_settings`

Mutating (`edit_scene`). No params lists `{ settings: [{ key, title, description, scope, type, value, default,
is_default, min, max, choices, owner, extension }] }` (`type`: `bool`, `int`, `float`, `text`; `extension` is the display
name). `{ key }` answers that row; `{ key, value }` sets it (a whole number is taken for a number setting); `{ key,
reset: true }` returns it to its default.

## `editor.extension_loc_sources`

Read-only. Answers `{ sources: [{ id, title, suffixes, owner, extension }] }`: the gather sources of active extensions
(`extension` is the display name). Run `editor.loc_gather` after it to gather their keys.

## `editor.extension_new`

Mutating (`edit_scene`). `{ id, name?, kind?, folder?, check? }`: `kind` is `code` (default) or `content`, `folder` defaults
to `extensions`. Creates the extension as the New extension form does and answers `{ id, name, kind, path, state }` (`path`
is the new directory, `state` is `available`). With `check: true` nothing is written and the answer is
`{ ok, problems: [{ code, field, message }] }` (`field`: `id`, `name`, `folder` or `null`).

## `editor.extension_presets`

Mutating (`edit_scene`). `{ extension?, scope?, save? | apply? | delete? }`; `scope` is `user` (default) or `project`;
at most one of `save`, `apply` and `delete`, each a preset name and each needing `extension`. Answers
`{ presets: [{ extension, scope, name, values }] }` (the presets of the scope, of `extension` when given) plus `saved`,
`applied: [key]` with `skipped: [{ key, reason }]`, or `deleted`.

## `editor.extension_validators`

Mutating (`edit_scene`). No params lists `{ validators: [{ id, description, owner, extension, switch, enabled }] }`
(`switch` is the project setting key, `extension` the display name). `{ id }` answers that row; `{ id, enabled: false }`
switches the validator off for the project (as its Project Settings checkbox does) and answers the row. `enabled`
without `id` is `invalid_params`. Read the findings with `editor.problems_panel { run: true }`.

## `editor.extension_tools`

Mutating (`edit_scene`). Answers `{ tools: [{ id, title, icon, owner, active }], overlays: [{ id, title, corner, owner,
shown }], active, handles }` (`handles`: the active tool's handle positions, or `null`). Params, applied in this order:

- `activate`: a tool id makes it active (as its Tools menu entry does); `""` or `null` for none.
- `overlay` with `shown`: show or hide an overlay.
- `drag: { handle, to: [x, y, z], steps? }`: drags a handle of the active tool from where it is to `to` in `steps` moves
  (default 4), through the same `Begin`/`Drag`/`End` calls the pointer makes; adds `undo_entry` (whether the drag pushed
  one undo step).
- `focus`: the handle index the keyboard nudge moves (the `[` and `]` keys); `focus` is always in the answer.
- `nudge: { direction, size?, handle? }`: the arrow keys' nudge. `direction` is `left`, `right`, `forward`, `back`, `raise`
  or `lower`; `size` is `fine` (0.01 m), `normal` (0.1 m, the default) or `coarse` (1 m); `handle` defaults to the focused
  one. One undo step; adds `undo_entry`. `extension_tool_handle_unknown` when the handle does not exist or does not move
  that way (a dial).
- `overlay_text`: draws that overlay off screen and adds `text` (its text runs in paint order).

## `editor.extension_asset_tool`

Mutating (`edit_scene`). `{ id, path }`, `path` project-relative (`assets/data/table.ron`). Returns
`{ id, path, owner, result }`, `result` being the tool's JSON.

## `editor.extension_panel`

Read-only. `{ id }` draws the panel once off screen, with the callback its dock tab runs, and returns
`{ id, title, dock, owner, text }`: `text` is every text run the panel painted, in paint order. Use it to check what a
panel shows without a window; take a screenshot of the docked tab for the look.

## Task flow

1. `plugin.list`, then `plugin.info { id }`: is the extension `active`, and which registrations does it have?
2. `editor.extension_ui`: the panel, action and tool ids.
3. `editor.extension_panel { id }` before and after `editor.extension_action { id }` to see the action's effect.
4. `editor.extension_asset_tool { id, path }` on an asset of a type the tool lists.
5. `editor.extension_tools { activate }`, then `{ drag }`, then `editor.undo` to check a tool's edit is one step.
6. `editor.extension_settings {}` for the settings; `{ key, value }` to change one, then read what the extension does
   with it.
7. `editor.extension_presets { extension, save: "Fine" }`, change a setting, then `{ extension, apply: "Fine" }` and
   `editor.extension_settings {}` to see it restored.
8. `editor.extension_new { id, check: true }` before `editor.extension_new { id }`, then `plugin.enable { id }`.
9. `editor.extension_loc_sources {}`, then `editor.loc_gather {}`: the source's keys are in `gathered.ftl`.
10. `editor.extension_validators {}`, then `editor.problems_panel { run: true }` for their findings; `{ id, enabled:
   false }` and run again to check the switch.

## Error codes

| Code | When |
|---|---|
| `extension_action_not_found` | no active extension registered that action id |
| `extension_action_failed` | the action returned an error or panicked (the message says which) |
| `asset_tool_not_found` | no active extension registered that tool id |
| `asset_tool_wrong_type` | the file's name ends in none of the tool's suffixes |
| `asset_tool_failed` | the tool returned an error or panicked |
| `bad_path` | `path` is absolute, contains `..`, or is not a file of the project |
| `no_project` | the editor has no project open (also `editor.extension_new` and project-scope presets) |
| `extension_panel_not_found` | no active extension registered that panel id |
| `extension_action_disabled` | the action's predicates do not hold for the selection it would run on |
| `extension_shortcut_bad_chord` | `keys` is not a chord (`Ctrl+Alt+G`) |
| `extension_shortcut_reserved` | `keys` is Ctrl+Shift+P (the command palette) |
| `extension_shortcut_conflict` | a built-in command, a fixed key or another extension action has the chord |
| `extension_setting_not_found` | no active extension declared that setting key |
| `extension_setting_invalid` | the value is of the wrong type, out of range, or not one of the choices |
| `extension_setting_write_failed` | `Regia.toml` could not be read, parsed or written |
| `extension_tool_not_found` | no active extension registered that viewport tool |
| `extension_tool_inactive` | `drag` with no active extension tool |
| `extension_tool_handle_unknown` | `drag.handle` is past the active tool's handles |
| `extension_overlay_not_found` | no active extension registered that overlay |
| `extension_new_bad_id` | the id is not 2 to 32 of `a`-`z`, `0`-`9` and `_` starting with a letter |
| `extension_new_reserved_id` | the id is a reserved name or method namespace |
| `extension_new_taken_id` | a project extension already has the id |
| `extension_new_bad_name` | the display name is longer than 64 characters or has a control character |
| `extension_new_bad_folder` | the folder is absolute, contains `..`, is not a folder extensions are found in (or inside one), or leads out of the project through a link |
| `extension_new_exists` | `<folder>/<id>` already exists (a link counts, whatever it points at) |
| `extension_new_write_failed` | a file could not be written |
| `extension_preset_bad_name` | the preset name is empty, longer than 40 characters, or has a character other than letters, digits, spaces, `_` and `-` |
| `extension_preset_not_found` | the extension has no preset of that name in that scope |
| `extension_preset_no_settings` | the extension declares no setting in that scope |
| `extension_validator_not_found` | no live extension validator has that id |
| `content_extension_bad_params` | `editor.content_extensions` or `editor.content_extension_columns` got a parameter of the wrong type, more than 500 paths, or an instance past 7 |
| `content_extension_unknown_column` | `show` or `hide` names no live extension column |
| `document_hook_bad_params` | `editor.extension_flush` got an `id` that is not a string |
| `document_hook_unknown` | no active extension registered that document hook |
| `F0002` | a required string parameter is missing |


## Workspaces (ADR-8197)

`regia_editor::extension::context::WorkspaceDesc` contains an owned `id`, display `title`,
an existing `editor_layout::LayoutDoc`, and optional `workspaces::EditorMode`. Registration
validates the layout and nonempty title before claiming the id. It needs `editor_panel`,
uses the extension's id prefix, and participates in disable and failed-reload restoration.
A workspace without a mode selects World.

`editor.workspace_list` lists it as `extension:<id>` with `extension` naming its owner and
`mode` naming its effective mode. `editor.workspace_set { id, mode? }` applies the registered
layout and mode; a parked layout returns on later visits. Disabled registrations disappear
from the switcher and cannot be applied, even if a dock is parked. A currently shown layout
remains usable after disable; its extension panels follow the existing removal behavior.
Errors use the existing extension codes: `capability_not_granted`, `registration_conflict`,
`manifest_invalid`, and `not_supported`. Agent errors and session persistence are documented
on [Editor layouts](editor-layouts.md).

Workspace registration rejects an empty title or invalid/newer layout with `manifest_invalid`;
missing `editor_panel` grants use `capability_not_granted`, and foreign or taken registration
ids use `registration_conflict`. No layout file is written during registration.

## Editor events and startup entries (ADR-13288)

Extensions and agents can follow what happens in the editor. Each event has a sequence number
that only grows, and its data uses project-relative paths with `/` separators. The kinds are:

| Kind | Data | When |
|---|---|---|
| `level_opened` | `{ path }` (`null` for an untitled level) | a level becomes the open level |
| `level_saved` | `{ path }` | a level file is written (Save, Save As, Save All) |
| `level_closed` | `{ path }` | the open level is replaced or closed |
| `asset_imported` | `{ path }` per created file | an import (synchronous, background job, drop, import dialog) created it |
| `asset_saved` | `{ path }` | a document editor saved it through its save hook |
| `asset_moved` | `{ from, to }` | a Content Browser or agent move or rename, and its undo and redo |
| `asset_deleted` | `{ path }` | a Content Browser, bulk or agent delete |
| `selection_changed` | `{ entities }` (entity bits) | the level selection changed |
| `play_started` | `{ kind }` (`play` or `simulate`) | a play session started |
| `play_stopped` | `{}` | the play session ended |
| `properties_changed` | `{ extension, edits, truncated }` | edits, an undo or a redo changed the level or an asset, once no pointer button is held |

`properties_changed` (ADR-16856) comes from the undo history. A drag, a scrub or a slider that writes on
every frame gives **one** event after the button is released, not one per frame; edits without a drag
give one event at the end of their frame. `edits` lists each place once:
`[{ document, entity, guid, asset, property }]`, at most 256, and `truncated: true` says there were more
(read everything again). `extension` is the id of the extension whose code made the edits, `null` for
the user and agents. **An extension's handlers do not get the event for its own edits**, so a handler may
write without calling itself; other extensions and agent subscriptions get it. Undoing an
extension's edit is the user's (or the agent's) edit, so the extension is told. A transaction counts
when it commits and not when it is rolled back. A change that is not on the undo history (a live preview,
a system of the edit world that writes components directly) gives no event.

The editor knows whose code runs in actions, asset tools, component actions, panels, overlays,
viewport tools, dialog answers, document hooks, startup entries and event handlers. Wrap edits made
elsewhere, for example in a system the extension added, in
`regia_editor::extension::origin::with_extension(world, "<id>", |world| …)`. An inspector customization
draws a widget for a value the Inspector writes: that edit is the user's.

From Rust, `regia_editor::extension::ToolExtensionContext::register_event_handler` takes an
`extension::events::EventHandlerDesc` (an owned id, the kinds it takes, where empty means all,
and a callback). Handlers run on the main thread at the end of a frame, in event order and then
in id order. A handler that returns an error or panics is recorded with its sequence number,
and the other handlers still run. Dispatch handles at most 4096 records per frame and retains
the remaining records for later frames. Pending handler memory grows with undelivered events.
`register_startup` takes an `extension::events::StartupDesc`.
Startup entries run once after a project opens (once per project root), in id order, and their
status line or error is kept. Both need the `editor_panel` grant and the extension's id prefix.
Like other registrations, they go away when the extension is disabled.

- `editor.events_subscribe { kinds? }` opens a subscription and answers
  `{ subscription, kinds }`. It receives only events that happen after it opens.
- `editor.events_poll { subscription, max? }` answers `{ subscription, events: [{ seq, kind,
  data }], dropped }`. Each event comes once. A subscription holds the latest 1024 events, and
  `dropped` counts the older ones it lost.
  `max` is a non-negative integer when given. At most 32 subscriptions stay open: opening another
  closes the one polled longest ago, which then answers `events_subscription_not_found`.
- `editor.events_unsubscribe { subscription }` answers `{ subscription, removed: true }`. An unknown
  subscription answers `events_subscription_not_found`.
- `editor.events_info` answers `{ kinds, last_seq, subscriptions, handlers, startup, failures }`.
  `startup` lists each entry with `ran`, `ok` and `message`.

## Tool UI kit (ADR-13288)

`regia_editor::extension::ui_kit` gives extension tools these pieces of editor UI:

- **Progress rows.** `start_progress(world, "<ext>.<name>", label)` publishes a row in background
  tasks (the status bar's jobs list) with a Cancel button. The returned `ProgressTask` is `Send`.
  A worker thread calls `set_progress`, `set_label`, `is_cancelled` and `finish` on it.
  `editor.cancel_task { id }` cancels the row, the same as clicking its button.
- **Message and confirm boxes.** `confirm(world, ConfirmRequest, on_answer)` opens a box built
  with `ConfirmRequest::message` (OK) or `ConfirmRequest::yes_no`, or with your own
  `DialogButton`s and a default. Enter picks the default and Escape picks the last button. In a
  headless editor, the box takes its default answer on the next frame. `on_answer` receives the
  key of the button that answered.
- **Parameter forms.** `form(world, id, title, initial, on_submit)` draws an editable form for
  any `T: Reflect + Serialize + DeserializeOwned` with the inspector's widgets. `on_submit`
  receives `Some(value)` on OK and `None` on Cancel. A form never answers itself, headless or
  not.
- **Asset picker.** `asset_picker(ui, name, filter, &mut value, &assets)` is the shared asset
  field: a search box, a list filtered by suffix, and Content Browser drops.

The agent methods:

- `editor.dialogs` lists the open boxes and forms. Each answers `{ id, kind, title }`. A box adds
  `message`, `buttons` and `default`; a form adds `values`. It also answers `open`, `top` and `veil`,
  the editor's whole dialog stack ([Dialog stack](shell-dialogs-docking.md)).
- `editor.dialog_answer { id, answer | values | cancel }` answers a box with a button key, or
  submits a form. `values` is merged over the current fields, and `cancel: true` cancels the
  form. The answer runs on the next frame.
- `editor.asset_picker { filter, search? }` answers `{ filter, search, choices }` from the asset
  catalog, the same as the picker's list.

Error codes:

| Code | Meaning |
|---|---|
| `events_bad_kind` | `kinds` names a kind outside the list above |
| `events_subscription_not_found` | the subscription is closed or never existed |
| `dialog_not_found` | no open box or form has that id (or it is already answered) |
| `dialog_bad_answer` | the answer is not a button key, or `values` do not fit the form's type |
| `ui_kit_bad_id` | (Rust) an id is not `<extension>.<name>` |
| `ui_kit_busy` | (Rust) a task or dialog with that id is already open |
| `ui_kit_bad_buttons` | (Rust) a box has no buttons, a repeated key, or a default that is not a button |

Stability: the event kinds, their data keys, the method names and these codes are stable. New
kinds and keys may be added, so ignore ones you do not know. The `RegistrationKind` variants
`EditorEventHandler` and `EditorStartup` are new. Code that matches on `RegistrationKind`
exhaustively needs an arm for them.

## Content Browser extension points (ADR-14939)

Columns, badges, drop handlers and source roots registered with the calls above show in every Content Browser.

- **Columns** follow the built-in columns in registration order, at `width` points (0 picks 90; 40 to 400). Each
  cell is asked once per asset and kept until the content index changes (an import, a rename, a file change on disk)
  or an extension is enabled, disabled or reloaded, so a value function may read files. Hidden columns are view state
  for the session: they are not saved and not on the undo stack.
- **Badges** draw in the bottom-left corner of a tile and at the right end of a list row's name; hovering the name
  lists them. `tint` is one of `Neutral`, `Accent`, `Ok`, `Warn` and `Error` and takes its color from the theme.
- **A callback that panics** shows `!` in its cell, with the panic text on hover. After three panics the column, badge
  or drop handler is off until the editor restarts, and the browser keeps drawing.
- **Drop handlers** get the dropped files and the absolute target folder (created first) and answer the
  project-relative paths they made; the import report lists them with the built-in imports.
- **Source roots** are listed by `editor.content_extensions`; the folder tree does not show them yet.

<!-- ignore-reason: a fragment of an extension's `build`; the compiled example is crates/regia_editor/tests/extension_browser_document_hooks.rs -->
```rust,ignore
editor.register_browser_column(BrowserColumnDesc {
    id: "quests.steps".into(),
    title: "Steps".into(),
    width: 0.0,
    value: Arc::new(|rel| BrowserCell::Number(count_steps(rel) as f64)),
})?;
editor.register_browser_badge(BrowserBadgeDesc {
    id: "quests.unfinished".into(),
    title: "Quest has open steps".into(),
    badge: Arc::new(|rel| has_open_steps(rel).then(|| BrowserBadge {
        icon: "?".into(),
        tint: BadgeTint::Warn,
        tooltip: "Open steps".into(),
    })),
})?;
```

## Document lifecycle hooks (ADR-14939)

A hook with `flush` is run before every level save (Save, Save As, Save All, saving on close, the agent's `editor.save_level`), so an
edit the extension still holds (a text field being typed into, a buffered tool stroke) reaches the level before the
file is written. `unsaved` answers `Some(detail)` while the extension holds such an edit: the hook then appears in
Save All as its own row (Save on it flushes and saves the level) and in the list the editor shows before it closes.
A hook that panics is counted as unsaved, so a close still asks.

`save_state` answers bytes to keep for the level just saved (at most 16 MiB; `None` removes them) and
`restore_state` gets them back when that level opens. They are kept per user under
`.regia/extension_state/<hook id>/<level path>.bin`, outside the level file, so they do not travel with the level
through version control.

## `editor.content_extensions`

Read-only. `{ paths?, instance? }`: `paths` is up to 500 project-relative asset paths, `instance` the Content Browser
(0 to 7, default 0). Answers `{ instance, columns: [{ id, title, width, owner, extension, shown, failures, disabled,
last_error }], badges: [{ id, title, owner, extension, failures, disabled, last_error }], drop_handlers: [{ id, title,
suffixes, shadowed, owner, extension, failures, disabled, last_error }], source_roots: [{ id, title, path, owner,
extension, read_only }], rows: [{ path, cells: { <column id>: { kind, text, value? , error? } }, badges: [{ icon, tint,
tooltip }], badge_errors }] }`. A cell's `kind` is `text`, `number`, `icon`, `error` (it panicked) or `disabled` (off
after three panics); `text` is what the list shows. `shadowed` lists the suffixes an earlier handler takes.

## `editor.content_extension_columns`

Mutating (`assets`). `{ show?: [id], hide?: [id], instance? }` shows or hides extension columns in one Content
Browser, as the column menu does, and answers `{ instance, columns: [live ids], shown: [ids] }`.

## `editor.extension_document_hooks`

Read-only. Answers `{ hooks: [{ id, title, owner, extension, flush, reports_unsaved, level_state, unsaved,
unsaved_detail, last_error }] }`: `flush`, `reports_unsaved` and `level_state` say which callbacks the hook has.

## `editor.extension_flush`

Mutating (`assets`). `{ id? }` runs one hook's `flush` (every hook without `id`) without saving and answers
`{ flushed: [ids], failed: [{ id, error }], unsaved: [ids still unsaved] }`.


<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.extension_action {"id": "<id>"}
editor.extension_asset_tool {"id": "<id>", "path": "<path>"}
editor.extension_panel {"id": "<id>"}
editor.extension_settings
editor.extension_shortcut {"id": "<id>"}
editor.extension_tools
editor.extension_ui
editor.asset_picker {"filter": "<filter>"}
editor.dialog_answer {"id": "<id>"}
editor.dialogs
editor.events_info
editor.events_poll {"subscription": 1}
editor.events_subscribe
editor.events_unsubscribe {"subscription": 1}
editor.extension_loc_sources
editor.extension_new {"id": "<id>"}
editor.extension_presets
editor.extension_validators
editor.content_extensions {"paths": ["<path>"]}
editor.content_extension_columns {"show": ["<id>"]}
editor.extension_document_hooks
editor.extension_flush {"id": "<id>"}
```
