# Editor interface language (agents)

The editor draws its own interface (menus, panels, dialogs, the status bar) from Fluent catalogs keyed `ed-*`
(`docs/specs/126-editor-localization.md`, ADR-13314). English is the source catalog and always loads. The language
can be switched while the editor runs: the next egui pass draws in it, with no restart, the same window and the same
layout. This page is about the editor's own text; the project's game text is the
[Editor Localization panel](editor-localization.md).

## Where catalogs come from

| Origin | What it is |
|---|---|
| `embedded` | A catalog built into the editor: English (`en`, the source) and German (`de`, `Deutsch`). |
| `override` | `<config dir>/l10n/<tag>/editor.ftl` in the editor's user config directory (the one holding `editor_prefs.ron`). It adds a language, or replaces an embedded one (keys it lacks show the English text). Each switch rereads the directory, so a catalog dropped there while the editor runs is selectable at once. A directory whose name is not a language tag, or a file that does not parse, is listed under `failed`. |
| `generated` | The three test locales, built from the English catalog: `en-XA` (accented and padded longer, to find clipped labels), `en-XD` (every label shows its key) and `ar-XB` (each text run reversed and drawn right to left, to check mirrored layout). |

A tag selects the nearest loaded catalog: `fr-CA` picks `fr` when there is no `fr-CA`, and case is ignored. Keys a
catalog lacks show the English text.

## Start-up choice

The first pass picks the first of these that names a loaded catalog:

1. `--editor-language <tag>` on the command line (`source: "flag"`);
2. the `REGIA_EDITOR_LANGUAGE` environment variable (`environment`);
3. the preference `appearance.language` when it is not `system` (`settings`);
4. the operating system's language (`os`);
5. otherwise English stays selected (`project`).

A later change of `appearance.language` (in Preferences or with `editor.prefs_set`) switches live with
`source: "settings"`; `editor.set_language` switches with `source: "agent"`.

## Methods

| Method | What it does |
|---|---|
| `editor.set_language { language, persist? }` | Switch the interface language. `language` is a loaded tag or a parent of one, `system` (the operating system's language, or English), or a test locale. The switch is queued and applied before the next pass draws. Answers `{ language, previous, direction, pseudo, key_display, generation, persisted }`: `language` is the tag the switch selects, `direction` `ltr` or `rtl`, `pseudo` whether it is `en-XA`, `key_display` whether it is `en-XD`, `generation` the value `editor.get_language` reports once the switch is drawn (the current value when nothing changes). `persist: true` also writes `appearance.language` (the tag as given, or `system`) to the preferences file; `persisted` is `false` when the editor has no config directory. Never on the undo stack. |
| `editor.get_language {}` | The interface language: `{ language, direction, pseudo, key_display, generation, source, rtl_text_supported, available, failed }`. `source` is what chose it (`flag`, `environment`, `settings`, `os`, `project`, `agent`). `rtl_text_supported` is `false`: egui lays text out left to right, so right-to-left languages get a mirrored layout while the characters inside a label keep their stored order. `available` lists `{ tag, name, direction, origin, coverage_percent }` for each loaded catalog (`name` in its own language), then the three test locales. `failed` lists `{ tag, error }` for catalogs that did not load. Before the first pass it answers from the catalogs on disk. |
| `editor.l10n_missing_keys { language? }` | Catalog checks for one language (default: the selected one) against English: `{ language, keys, missing, stale, placeholder_mismatch, duplicates, unresolved, unknown }`. `keys` is the number of English keys; `missing` lists keys the catalog lacks, `stale` translations whose `# regia-source:` hash no longer matches the English text, `placeholder_mismatch` keys whose `$variables` differ from English, `duplicates` keys defined twice, `unresolved` keys the running editor asked for that no catalog defines, `unknown` keys English does not have. On a correct build every list is empty for `en`, `en-XA` and `ar-XB`. |

Waiting for a switch: poll `editor.get_language` until `generation` reaches the value `editor.set_language`
answered, or `play.wait_until` on the reflected resource `EditorLanguageState` (`generation`, `language`).

```json
{"method": "editor.set_language", "params": {"language": "fr", "persist": true}}
{"result": {"language": "fr", "previous": "en", "direction": "ltr", "pseudo": false, "key_display": false, "generation": 4, "persisted": true}}
```

A switch and the catalog reloads it applies advance `generation` once. Refreshing a changed catalog with the
same tag also advances it once; repeating a request with no catalog or language change does not. Newly discovered
catalogs that cannot load are refused before a switch is queued. Keep override files stable between a request and
the next pass when waiting for its returned generation.

## Preferences

| Key | Kind | Default | Meaning |
|---|---|---|---|
| `appearance.language` | text, at most 35 bytes | `system` | `system` or a language tag. The flag and the environment variable win over it. |
| `appearance.language_test_locales` | bool | `false` | List `en-XA`, `en-XD` and `ar-XB` in the language picker. The agent methods accept them either way. |

## The language picker

Preferences, **Appearance**, **Language** is a drop-down over `System (<detected language>)` and every loaded
catalog, each shown as its own name and tag (`Deutsch (de)`); a test locale shows its tag. Choosing a row writes
`appearance.language` and the editor switches on the next pass. The control is reachable with Tab, opens with Enter,
moves with the arrow keys and picks with Enter; its accessible name is the preference's label. A language change is
a setting, never an undo step. An agent drives the same preference with `editor.prefs_set { "values":
{ "appearance.language": "de" } }`, or switches without persisting with `editor.set_language`.

## Right-to-left layout

When the selected language is right to left (`direction: "rtl"`, for example the `ar-XB` test locale), the shell is
drawn mirrored from the next pass: the menu bar starts at the right edge with its first menu rightmost, the status bar
and panel toolbars run right to left, and panel text aligns to the right edge. **Reset layout** (or a first start)
under a right-to-left language builds the default dock with the side panels swapped at the same widths: the Outliner
on the right, the Inspector on the left. A saved or dragged layout is never mirrored. The 3D viewport, node-graph
canvases, timelines, curve editors, color pickers and the gizmo are not mirrored, because their left-to-right axis
carries meaning. Switching back to a left-to-right language restores the left-to-right drawing at once.
`rtl_text_supported` stays `false`: the characters inside a label keep their stored order.

## Errors

| Code | When |
|---|---|
| `invalid_params` | A required parameter is missing or a parameter has the wrong JSON type. Type errors also name `data.param` and `data.expected`. |
| `l10n_bad_language_tag` | `language` is not `system` or a language tag (2 to 8 letters, then subtags of 1 to 8 letters or digits joined by `-`, at most 35 bytes). |
| `l10n_unknown_language` | No loaded catalog (or readable, valid override in the config directory) matches the tag. `data.available` lists the tags that do. |
| `l10n_pref_write_failed` | `persist: true` and the preferences file could not be written (read-only because a newer editor wrote it, or a write error). `data.language` names the language; the switch itself was still queued. |

A `language` that is not a string, a missing `language`, or a `persist` that is not a boolean is `invalid_params`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.get_language
editor.l10n_missing_keys
```
