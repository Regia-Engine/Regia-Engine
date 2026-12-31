# Editor layouts, workspaces and feature profiles (agents)

ADR-7753. Code: `regia_editor::{workspaces, feature_profiles, window_state}`. The single dock layout of the project and the
user's default (`editor.layout_get`, `editor.layout_save`, `editor.layout_apply`, `editor.layout_reset`) are on
[Editor preferences, keymap, layout and project settings](editor-preferences.md); this page adds named layouts,
workspaces, maximize and the full-screen viewport, pane changes, feature profiles and the main window state.

Every method below queues the same request the matching control queues (the View menu, the toolbar's workspace
switcher, a tab group's `+` popup, a tab's context menu, the palette, Ctrl+Space and F11), so the agent route and the
person's route run one code path. Queued changes apply on the editor's next frame.

## Files

| What | Where | Shape |
|---|---|---|
| A named layout | `<user config>/regia/layouts/<name>.editor_layout.ron` | `editor_layout.ron` version 5 (closed tabs, the grid, the motion-database window and pinned Inspectors, plus utility panel tabs `utility:<id>` and panel instances; version 1 to 4 files read as version 5) |
| A named layout flagged as a workspace | `<user config>/regia/layouts/<name>.workspace.editor_layout.ron` | the same |
| A per-mode layout override | `<user config>/regia/layouts/modes/<mode>.editor_layout.ron` | the same (`editor_layout.ron` version 5; ADR-14111, ADR-15815) |
| A built-in World-mode workspace's layout override (every one but `level`) | `<user config>/regia/layouts/modes/ws_<workspace>.editor_layout.ron` | the same (ADR-14111) |
| A saved feature profile | `<user config>/regia/profiles/<name>.editor_profile.ron` | `.editor_profile.ron` version 1 |
| The project's active profile | `<project>/.regia/editor_profile.ron` (absent: Full) | `.editor_profile.ron` version 1 |
| The main window state | `<user config>/regia/editor_window_state.ron`, one record per project path | `editor_window_state.ron` version 1 |

Layout names are 1 to 64 ASCII letters, digits, spaces, `-` and `_`, compared without case (saving `Wide` over `wide`
replaces it). A newer editor's file is never overwritten.

## Named layouts

| Method | Params | Does |
|---|---|---|
| `editor.layout_list` | none | `{ layouts: [{ name, workspace, path }], dir }` |
| `editor.layout_save_named` | `name`, `workspace?`, `rename_from?` | saves the shown layout under `name` (as a workspace when `workspace`); with `rename_from`, renames that layout instead |
| `editor.layout_apply_named` | `name` | shows the layout (checked now, shown next frame) |
| `editor.layout_delete` | `name` | deletes the layout's file |

Set as my default is `editor.layout_save { scope: "user" }`; Reset to built-in is `editor.layout_reset`.

```json
{"method": "editor.layout_save_named", "params": {"name": "Wide", "workspace": false}}
{"method": "editor.layout_apply_named", "params": {"name": "wide"}}
```

## Workspaces

| Method | Params | Does |
|---|---|---|
| `editor.workspace_list` | none | `{ workspace, mode, maximized, fullscreen, parked, pending_requests, mode_overrides, mode_layout_overrides, workspaces: [{ id, title, built_in, mode, extension, description, panels, opens_profiler }] }` |
| `editor.workspace_set` | `id`, `mode?` | switches workspace next frame; an optional mode overrides this workspace and persists across restarts |

Built-in ids: `level` (the built-in layout), `animation`, `materials`, `ui`, `world` (terrain, procedural graphs, the 2D
mode, layers, world settings), `cinematics`, `debug` (also opens the profiler window). A user workspace is
`user:<layout name>`. Switching parks the shown dock under the workspace it leaves for the rest of the session, so
switching back shows the same tree byte for byte; documents stay open (they live in their editors, not in tabs). The
palette has `workspace.<id>` for every built-in workspace and `workspace.user:<name>` ("<name> workspace") for every
saved user workspace; `editor.command { run: "workspace.user:<name>" }` switches to it, and a name with no saved workspace
answers "No workspace named <name>".

ADR-8197 adds `terrain` and `tiles2d` workspaces. The mode ids are `world`, `terrain`,
`tiles2d`, `animation`, `ui_design` and `modeling` (polygon modeling, ADR-10879: no built-in workspace; set it with
`mode`, see [Modeling mode](modeling-mode.md)). Level and World use World; Animation and UI use
Animation and UI design. Materials, Cinematics and Debug default to World. The mode
brings forward its existing tool palette and shows related tool-panel buttons in a toolbar
strip. Terrain enables terrain brushing; 2D tiles enables tile painting and disables terrain
brushing. Leaving either completes a current stroke and deactivates its viewport tool.
Documents and tool settings remain in their existing resources. A fresh workspace or explicit
mode change brings forward the palette; returning to a parked workspace preserves its tab
selections while activating its mode. The toolbar can bring its palette forward again.

The workspace list's top-level `mode` is the current mode id. Each workspace entry also
has `mode` and `extension` (the owning extension id, or null). The optional `mode` parameter
must be one of the ids above, never null. Workspace mode overrides persist in
`editor_prefs.ron` (`layout.workspace_modes`) and are listed under `mode_overrides`.

**Per-mode layout overrides** (ADR-14111, ADR-14298). Only the built-in workspace that declares a
mode (`animation`, `ui`, `terrain`, `tiles2d`) owns new writes to its layout override file,
`<user config>/regia/layouts/modes/<mode>.editor_layout.ron` (version 5, the same file as a named layout). It is written
when a layout of that workspace was edited and the editor switches away from the workspace or
exits, or when `editor.layout_save { scope: "mode" }` asks for it. A layout edit is a change to the
tabs a layout saves or to their tree (a panel opened, closed or moved, a split resized). A feature
profile's pass over a dock (its hidden panels leave and return), game tabs, extension tabs, a shown
tab and initial window placement never write a file. User edits survive profile changes and edits
queued after a workspace switch in the same frame. Saved layouts include temporarily profile-hidden
panels in their original slots; manually closed panels remain closed (ADR-14380). Floating moves
and resizes after placement count as edits; automatic screen clamping does not. Maximizing alone
is not an edit, while closing a maximized tab closes it in the saved dock too. Whole-layout
replacements reapply the active profile and discard the previous layout's hidden slots; explicit
mode saves refresh even when the replacement changes only hidden panels. Reapplying an unchanged
canonical layout while panels are hidden does not count as an edit.
`user:<name>`, `extension:<id>` and `level` own no override file: they show their saved layout and
keep their edits for the session. The other built-in World-mode workspaces (`materials`, `world`,
`cinematics`, `debug`) keep their own `layouts/modes/ws_<workspace>.editor_layout.ron` by the same
rule. `editor.workspace_list` lists the modes that have a file under `mode_layout_overrides`. Mode
overrides and per-mode layout overrides save on exit whether or not `layout.save_on_exit` is on; that
preference governs the project layout only. Named layouts and user workspaces (`user:<name>`) also
save and restore utility panel tabs (`utility:<id>`), resolving each tab's definition on restore and
dropping any missing definition. Built-in and extension declarations provide startup defaults when
no override is saved.

| Method | Params | Does |
|---|---|---|
| `editor.layout_save` | `scope: "mode"` | saves the canonical workspace layout, including profile-hidden panels, as the active mode's override and adds `saved_to`; only while the built-in workspace that declares the mode is active (`bad_scope` in World mode, in Modeling mode, which no built-in workspace declares, and on any other workspace) |
| `editor.layout_reset` | none | queues the built-in layout for the next frame; `deletes` lists the override file the reset removes on that frame: the mode's file on the mode's workspace, `ws_<workspace>.editor_layout.ron` on another built-in World-mode workspace, `[]` when the active workspace owns none. The project layout and the named layouts are not touched |

```json
{"method": "editor.layout_save", "params": {"scope": "mode"}}
{"method": "editor.layout_reset", "params": {}}
```

A reset on the Terrain workspace with a saved override replies
`{ "queued": ["reset"], "deletes": ["<user config>/regia/layouts/modes/terrain.editor_layout.ron"], ... }`, the rest being the
`editor.layout_get` result.

Extensions contribute `extension:<extension id>.<workspace name>` entries, marked with
`(extension)` in the switcher. See [Editor extensions](editor-extensions.md).

```json
{"method":"editor.workspace_set","params":{"id":"terrain"}}
{"method":"editor.workspace_set","params":{"id":"user:Review","mode":"animation"}}
```


### Legacy mode files (ADR-14380)

Existing `layouts/modes/modeling.editor_layout.ron` files remain readable on built-in workspaces
with a Modeling override, including Level. They are read-only compatibility files: new mode saves
are still refused with `bad_scope`, and `layout_reset` does not delete the shared legacy file.
Select Full before saving a recovery copy so no panel is hidden. To keep an independent copy, save the shown layout with `editor.layout_save_named` using
`workspace: true`, then select `user:<name>` with `mode: "modeling"`. Back up the old file before
removing it. User and extension workspaces continue to read their own layouts.

Other nondeclaring built-in workspaces no longer load another mode's shared override. Existing
Animation, Terrain, UI design and 2D tiles files remain available on their declaring workspaces;
save one as a named workspace to reuse it independently. World-mode `ws_<workspace>` paths stay
unchanged. Mode ownership restricts automatic writes as well as `layout_save {scope:"mode"}`.

The `editor_workspaces` regressions for ADR-14380 cover same-frame switch/swap, no-op Full
reselection, profile changes across restart, a floating stack hidden before its first draw,
legacy Modeling restoration, rectangle-only moves, transient split geometry, maximized closes and
layout replacements while a profile hides panels.


## Maximize and the full-screen viewport

`editor.maximize_panel { panel?, fullscreen? }` toggles. Without `fullscreen`: a tab is maximized to the whole dock area
(`panel`, else the focused tab, else the viewport), or, when one is maximized, the exact previous dock comes back. With
`fullscreen: true`: the viewport alone with the menu bar, toolbars and status bar hidden, or back. The commands are
`view.maximize_panel` (Ctrl+Space) and `view.fullscreen_viewport` (F11), both rebindable with `editor.keymap_bind`. While
a tab is maximized, `editor.layout_get` and every layout save report the dock it replaced.

Escape order in the editor window: a panel that uses Escape keeps it; a running play session stops; then full screen
ends; only then does Escape ask to close the editor. One press does one of these.

## Pane changes

`editor.panel_replace { to, from? | near? }`: with `from`, `to` takes that tab's place (Replace with in the tab's
context menu); otherwise `to` is added to the tab group of `near`, or the focused group (the group's `+` popup). A panel
open elsewhere moves, so it is never in two places. The `+` popup also lists the group's own tabs (the list of a crowded
tab bar); picking one brings it forward. Dragging an asset or entity over a tab for 30 frames brings that tab forward.

Every tab bar ends in an overflow button (`▾`, right of the `+`) whose menu lists the group's hidden tabs: the ones
scrolled out of a crowded bar or clipped at its end. Picking one brings it forward and scrolls it into the bar.
`editor.tab_overflow` (no params, read-only) returns the same lists as of the last drawn frame:
`{ groups: [{ surface, node, tabs, hidden }], drawn }` (`tabs` and `hidden` are panel ids in tab order; `drawn` is false
before the dock has drawn once, when every `hidden` list is empty). Bring a hidden tab forward with
`editor.panel_replace { to, near }`, `to` being the hidden tab.

Area parameters accept a built-in panel id or `area:<surface>:<node>`, using the indices in
`editor.tab_overflow`. Addresses resolve against the last published dock, including extension
panels; use a fresh query after a layout edit. Queued edits retain the resolved panel anchors
and revalidate their areas at application time.

`editor.layout_join { from, into }` merges the entire area containing panel `from` into
the neighboring area containing panel `into`. Tabs append in order; the target keeps its
active tab. The empty source area collapses. Both areas must be on the same surface and
share an edge of positive length. Diagonal contact is not a neighbor.

`editor.layout_swap { from, with }` exchanges the two areas' entire tab stacks and their
active tabs. Their geometry stays in place; areas may be on different surfaces. Identifying
two tabs in the same area is refused for both operations. Both methods validate against the
last published layout and queue one atomic edit, then validate again when applied. They
return `{ queued: { from, into } }` or `{ queued: { from, with } }`. Missing or closed panels
and invalid area pairs cause no partial edit. There is no layout undo history at this base;
these view changes never enter the document undo stack.

The tab context menu and **Add panel** menu expose **Join with neighbor**, **Swap with**,
**Replace with**, **Maximize (Ctrl+Space)** and **Hide panel**.
Use Tab and Enter to open Add panel and navigate its menus with the keyboard. Its spoken
name is Add panel; the overflow control is Hidden tabs. Menu activations run once per frame.
Hiding a panel (through **Hide panel**, its tab close button, `editor.layout_apply { hide }`,
or a feature profile) records its exact dock slot — tab index and neighbors within its group,
collapsed split axis/side/fraction, or floating window rectangle — so showing it again
returns it to the exact slot it was hidden from (ADR-14111). Utility panel tabs use their
`utility:<id>` tab id in `editor.tab_overflow`, `editor.maximize_panel`, `editor.panel_replace`,
`editor.layout_join`, `editor.layout_swap` and `editor.layout_apply`.

## Feature profiles

| Method | Params | Does |
|---|---|---|
| `editor.feature_profile_get` | none | `{ active, hidden_panels, hidden_kinds, built_in, saved, areas, format_version }` |
| `editor.feature_profile_set` | `name` or `profile`, `save_as?` | makes it the open project's active profile; `save_as` also saves it to share |

Areas: `3d`, `2d`, `animation`, `ui`, `networking`, `terrain`, `procgen`, `audio`, `scripting`. A profile hides whole
areas, single panels (`hidden_panels`, panel ids) and Create entity kinds (`hidden_kinds`). Hidden panels leave the
View ▸ Panels list, the palette's `window.open_*` commands, the `+` popup and Replace with; their open tabs close and
come back to their exact old slot (tab index, collapsed split, or floating window) when a profile shows them again. Hidden kinds leave the Create menu and the palette's `create.*` commands.
Agents keep every method. Built-in profiles: `Full` (hides nothing) and `UI only` (every area but `ui`).

```json
{"method": "editor.feature_profile_set", "params": {"profile": {"name": "No audio", "hidden_areas": ["audio"]}, "save_as": "No audio"}}
```

## Main window state

When the editor exits, it records for the open project the main window's monitor, size, position, full-screen and
maximized state, the open level and the documents open in the Material and animation graph editors. On the next start of
the same project the window opens there (a monitor that is gone falls back to the primary display, centered; a window
off its monitor is centered on it; Wayland places windows itself), the level reopens when the editor still shows a new
unsaved level, and the documents reopen one per frame through the Content Browser's open route. No agent method: the
record follows the window.

## Panel instances

ADR-8145 (row (a) of ADR-8105, parity row P-003). Code: `regia_editor::panel_instances`. The Outliner, the Content
Browser and the Inspector may each be open up to eight times. The first is the plain tab (`outliner`, `content`,
`inspector`, instance 0); Window ▸ New Outliner, New Content Browser and New Inspector (palette `window.new_outliner`,
`window.new_content`, `window.new_inspector`) open the lowest free instance 1 to 7 as the tab `<panel>#<n>`, titled
"Outliner 2" to "Outliner 8", beside its panel. Each instance has its own state: an Outliner its search text, row cache
and columns (the view state's tree `outliner#<n>`; the first keeps `main`), a Content Browser its folder, search, view
mode (list or grid, tile size) and Filter chips, an Inspector its lock and its property search, Modified only and
component filter (KI-ED-024, ADR-10178). An Outliner copy that shows the play world (or a client's world) reads and
edits the project's columns and row colors, not a copy kept in the play world, so what it changes is saved to the
project's view file and still there after the play session. Closing an instance drops its state; a new instance starts
fresh.

| Method | Params | Does |
|---|---|---|
| `editor.panel_new_instance` | `panel` (`outliner`, `content` or `inspector`) | queues the lowest free instance for the next frame. Reply `{ panel, instance, title, queued }` (`panel` is the tab id, `outliner#1`) |

The tab ids work wherever a panel id does (`editor.layout_apply { open }`, `editor.panel_float`, `editor.maximize_panel`);
`editor.panel_instances` reports each tab's `instance`. `editor.layout_get` lists the tabs and, under `layout.instances`,
what each open instance shows, as the layout file saves it (version 3): `filter`, `folder`, `columns` and `locked`
(`guid:<32 hex>`), each left out when it is the default. A layout given to `editor.layout_apply` brings its
`instances` back with the tabs; a locked guid the open level lacks restores unlocked.

```json
{"method": "editor.panel_new_instance", "params": {"panel": "outliner"}}
{"method": "editor.outliner_columns", "params": {"tree": "outliner#1", "set": {"tags": true}}}
{"method": "editor.layout_get", "params": {}}
```

## Error codes

| Code | When |
|---|---|
| `bad_layout_name` | the name is empty, longer than 64 characters or uses other characters |
| `layout_not_found` | no layout has that name |
| `layout_exists` | a rename's new name is taken |
| `too_many_layouts` | 256 named layouts are saved already |
| `layout_io`, `layout_parse`, `layout_newer`, `layout_invalid` | the file cannot be written or read, or does not build |
| `no_user_config` | the editor keeps no per-user files (a bare test world) |
| `no_layout` | the editor has not drawn a layout yet |
| `unknown_workspace` | no workspace has that id |
| `unknown_panel` | no panel has that id |
| `panel_not_instanced` | `editor.panel_new_instance` named a panel without instances, or an instance id instead of the plain id |
| `panel_instances_full` | eight instances of the panel are open or queued |
| `panel_not_open` | the tab to maximize, replace or add next to is not open |
| `bad_scope` | `editor.layout_save` with a `scope` other than `project`, `user` or `mode`, or `mode` where no file belongs to the view: World mode, a mode no built-in workspace declares, or a workspace other than the one declaring the mode |
| `bad_pane_request` | a required pane parameter is missing, both `from` and `near` are given, both panels share an area, or join areas are not neighbors |
| `workspace_mode` | `mode` is not a supported mode id |
| `unknown_profile` | no built-in or saved profile has that name |
| `bad_profile` | no `name` or `profile`, an empty or long name, or a list over 512 entries |
| `profile_parse`, `profile_newer`, `profile_io` | the profile does not parse, is from a newer editor, or cannot be written |
| `no_project` | a profile needs an open project |

## Tests

`cargo test -p regia_editor --test editor_workspaces` (two named layouts survive a restart and each restores its tree;
switching workspace and back is byte-equal; every built-in workspace opens its panels; Ctrl+Space and F11 from the
keyboard; add and replace from the tab controls equal the agent op; UI only hides from View, palette and Create and Full
brings them back; the window state, level and asset documents come back for the same project).
`cargo test -p regia_editor --lib workspaces feature_profiles window_state`.

Per-mode layout overrides and hidden slots (ADR-14111, ADR-14298), in the same test target:
`an_unedited_mode_writes_no_layout_override` (on the UI only profile, Terrain then Level then exit writes no
override, nor does exiting from Terrain; a shown tab writes none; a closed and a moved panel each write it),
`only_the_declaring_workspace_writes_its_mode_layout` (`user:Review` in Animation mode never changes the
Animation workspace's file or its own, before and after a restart; the exit save on Terrain writes the
Terrain layout, also with `layout.save_on_exit` off, which then leaves the project layout alone),
`a_closed_floating_panel_reopens_at_its_rectangle` (the tab close button keeps the floating window's
rectangle; an override saved on a switch away restores it after a restart),
`mode_scope_saves_only_on_the_mode_workspace_and_reset_lists_what_it_deletes`, and
`utility_panel_ids_work_in_pane_operations` (`utility:<id>` in `editor.layout_apply { open }`,
`editor.layout_apply { hide }`, `editor.panel_replace`, `editor.layout_join` and `editor.layout_swap`).

### Localized status text

Workspace commands and applied view requests show status in the editor's language, including
the pseudo-locale. Built-in workspace and panel names resolve before being inserted into a
status message; user layout names remain verbatim. Translations may reorder the named arguments.
`editor.command` response messages, workspace IDs, panel IDs and error codes keep their source
English/protocol values (spec 126 § 3.2).

`cargo test -p regia_editor --test workspace_status_l10n` checks pseudo-localized command and
view-request statuses, translated argument ordering, user names, and source-language replies
through the registered `editor.command` handler. The review proof remains in
`workspaces::tests::workspace_command_and_status_text_follow_pseudo_localization`.

## Dock drop targets and Move to

ADR-13290. Code: `regia_editor::dock_targets`. Every tab group on the main surface is an area with a zone: the largest
area is the `center` (the first one wins a tie), a wider-than-tall area is a `row`, a taller-than-wide one a `column`,
and a tab group in a floating window is a `window`. Each panel accepts some zones: the viewport docks in `center` and
`window`; the Outliner, Inspector and Layers in `column` and `window`; the Output Log and Content Browser in `row`,
`column` and `window`; the sequencer, curve, montage, animation clip and UI animation editors in `row`, `center` and
`window`; every other panel anywhere.

While a tab is dragged, only the tab groups that accept it are outlined. Over a group that refuses it, the drop
preview is muted and releasing leaves the layout unchanged. The tab context menu and the group's **Add panel** menu have
**Move to**: a small map of the dock with one button per area at its place (the panel's own area is selected, refusing
areas are disabled) and **New window**. The map works from the keyboard: Tab to Add panel, Space, Tab to Move to,
Space, Tab to an area, Enter.

| Method | Params | Does |
|---|---|---|
| `editor.dock_targets` | `panel` | read-only: `{ panel, accepted, areas: [{ area, zone, tabs, own, accepts }], window, drag }`. `accepted` lists the panel's zones; `accepts` is whether the panel may move to that area; `window` whether it may float. `drag` is `{ panel, lit, over_refusing }` while a tab drag is in progress (the dragged panel, the outlined areas, and whether the pointer is over a refusing area), else `null` |
| `editor.panel_move` | `panel`, `to` (a panel id, an `area:<surface>:<node>` address, or `window`) | moves the one tab `panel` into the area of `to`, or into a new floating window, and makes it the focused tab. Reply `{ queued: { panel, to }, zone, accepted }` |

`editor.panel_move` validates against the last published layout and queues one edit, which validates again when it
applies. A refused move changes nothing. Like join and swap, moves are view changes and never enter the document undo
stack; `edit_scene` permission is required.

```json
{"method": "editor.dock_targets", "params": {"panel": "outliner"}}
{"method": "editor.panel_move", "params": {"panel": "content", "to": "inspector"}}
{"method": "editor.panel_move", "params": {"panel": "outliner", "to": "window"}}
```

## Layout files

ADR-13290. View ▸ Layouts has **Export…** beside each saved layout and **Import…** under Save. Export writes the named
layout to a file of your choice in the current `editor_layout.ron` shape (format version 5: panel instances,
closed-tab slots, the grid, the motion-database window and pinned Inspectors when those records exist);
the suggested file name is the layout's own file name, `<name>.editor_layout.ron` or
`<name>.workspace.editor_layout.ron`. Import reads such a file on another machine and saves it as a named layout.
A version 1 to 4 file still imports; `regia upgrade-project` rewrites only its version number (ADR-15815).

| Method | Params | Does |
|---|---|---|
| `editor.layout_export` | `name`, `path` | writes layout `name` to `path` (atomically; parent folders are created). Reply `{ exported: { name, workspace, path }, path }` |
| `editor.layout_import` | `path`, `name?`, `workspace?`, `replace?` | checks the file (it must read and build a dock), then saves it as a named layout. `name` defaults to the file's layout name (or its stem); `workspace` defaults to what the file name says, else `false`; an existing layout of the name is kept unless `replace`. Reply `{ imported: { name, workspace, path }, layouts }` |

Paths are file system paths on the editor's machine; give absolute paths (a relative path is relative to the editor's
working folder). Export and import are per-user view files and never enter the document undo stack; `edit_scene`
permission is required.

```json
{"method": "editor.layout_export", "params": {"name": "Wide", "path": "/home/me/Wide.editor_layout.ron"}}
{"method": "editor.layout_import", "params": {"path": "/home/me/Wide.editor_layout.ron", "name": "Wide laptop", "replace": true}}
```

### Error codes (dock targets and layout files)

| Code | When |
|---|---|
| `drop_target_rejected` | `editor.panel_move` named an area whose zone the panel does not accept |
| `bad_pane_request` | `panel` and `to` are in the same area, `panel` is an area address instead of a tab, `panel` is already alone in its window (`to: window`), or the move would leave the main dock without a tab |
| `panel_not_open` | the panel to move, or the panel naming the target area, has no tab |
| `unknown_panel` | no panel has that id |
| `no_layout` | the editor has not drawn a layout yet |
| `bad_path` | `path` is missing, empty or not a string |
| `layout_not_found` | no saved layout has that name (export), or no file is at `path` (import) |
| `bad_layout_name` | export without `name`, or an import name that is empty, too long or uses other characters (a file name that names no layout needs `name`) |
| `layout_exists` | an import's name is saved already and `replace` is not set |
| `too_many_layouts` | 256 named layouts are saved already |
| `layout_io`, `layout_parse`, `layout_newer`, `layout_invalid` | the file cannot be written or read, is from a newer editor, or does not build a dock |
| `no_user_config` | the editor keeps no per-user files (a bare test world) |

Tests: `cargo test -p regia_editor --test editor_workspaces panel_move_rejects_invalid_zone
layout_export_import_round_trips_instances`, `cargo test -p regia_editor --test editor_workspace_extensions
dock_map_move_from_keyboard`, `cargo test -p regia_editor --test editor_dock_drag` and
`cargo test -p regia_editor --lib dock_targets`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.dock_targets {"panel": "<panel>"}
editor.feature_profile_get
editor.layout_delete {"name": "<name>"}
editor.layout_export {"name": "<name>", "path": "<path>"}
editor.layout_import {"path": "<path>"}
editor.layout_join {"from": "<from>", "into": "<into>"}
editor.layout_list
editor.layout_swap {"from": "<from>", "with": "<with>"}
editor.maximize_panel
editor.panel_move {"panel": "<panel>", "to": "<to>"}
editor.panel_replace {"to": "<to>"}
editor.tab_overflow
editor.workspace_list
```
