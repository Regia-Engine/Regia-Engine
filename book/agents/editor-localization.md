# Editor Localization panel (agents)

The editor's **Localization** panel (ADR-3260) shows the project's Fluent files as a table: one row per key, one column per
locale (the source locale first). It reads what `regia loc` reads (`assets/localization/localization.ron` and each
`assets/localization/<locale>/*.ftl`, `docs/specs/content-data.md` § 1.2), so the table, the CLI and the runtime agree.
It does not edit the locale list; that is Project Settings' job.

Each cell has a **state**:

| State | Meaning |
|---|---|
| `source` | The source locale's own text. |
| `translated` | A translation (made against the current source text, or with no recorded source). |
| `stale` | A translation whose `# regia-source:` hash (written by `regia loc import` and by this panel) differs from the current source text. |
| `placeholder` | Only the `# TODO translate` copy that `regia loc gather` wrote. |
| `draft` | No reviewed text, but an unreviewed draft: it does not ship (see [Drafts](#drafts)). |
| `missing` | The locale's files do not define the key, and no draft does. |

Filters: `all`, `missing`, `untranslated` (missing, placeholder or draft), `draft` (the cell has a draft, also beside
a reviewed text), `stale`, and `long` (the translation has more
characters than the source text times `long_ratio`, default 1.5). Progress per locale is `regia_ui::loc_po::coverage`,
the same numbers as `localization.coverage`.

In the panel: click a cell to edit it below the table, then **Apply**; **Find usages** lists where the selected key is
used; **Gather** runs the gather pipeline; **Pseudo (viewport)** pseudo-localizes the viewport's runtime text.
The **Exchange** row exports a locale for a translator and imports the file they return (see
[Export and import](#export-and-import)). **Compile** validates the locales and writes the shipping bundles
(see [Compile](#compile)). The **context** column shows each key's translator context and can be edited (see
[Translator context](#translator-context)). The toolbar's **Preview language** picks the language the viewport and play
show (see [Preview language](#preview-language)).

## Methods

| Method | What it does |
|---|---|
| `editor.loc_table { locale?, filter?, search?, long_ratio?, page?, page_size? }` | The table. `rows[].cells` has one entry per shown locale (the source and `locale`, or every locale): `{ state, text, file, line, long, draft }`; `draft` is `null` or `{ text, origin, stale, file, line }`. `coverage` lists `{ locale, messages, translated, untranslated, placeholders, stale, percent }` per target locale. `issues` lists parse errors and duplicate keys (`loc_parse_error`, `loc_duplicate_key`), draft files included, and a drafts directory of no target locale (`loc_draft_unknown_locale`). Pages are 0-based, 50 rows by default, at most 500. The panel shows what the call asked for. |
| `editor.loc_set { key, locale, text }` | Set one translation (or, in the source locale, the source text). Answers `{ key, locale, file, created, changed, warnings, undo_depth }`. |
| `editor.loc_draft_set { key, locale, text, origin? }` | Write an unreviewed translation as a draft (see [Drafts](#drafts)). `origin` is `machine` (default) or `human`. Answers `{ key, locale, file, created, changed, origin, warnings, undo_depth }`. |
| `editor.loc_draft_promote { locale, keys, allow_stale? }` | A reviewer accepts drafts: each text becomes the reviewed translation and its draft is removed, all `keys` or none, as one undo step. Answers `{ locale, promoted, files, warnings, undo_depth }`. |
| `editor.loc_draft_discard { locale, keys }` | Remove drafts without using them; reviewed translations stay. Answers `{ locale, discarded, files, undo_depth }`. |
| `editor.loc_gather { dry_run? }` | Run `regia loc gather`'s pipeline: the `.ron` and `.rs` text scan of `gather.roots`, the conversations, the dialogue lines, subtitle cues and voice names. Each locale's `gathered.ftl` gains the keys it lacks. Answers `{ files_scanned, keys, bad_keys, files: [{ locale, path, added }], written }`. |
| `editor.loc_usages { key }` | Where the key is used: `usages: [{ file, line, kind, via }]` with `kind` one of `ui`, `scene`, `conversation`, `dialogue`, `code`, `asset`. With a loaded asset registry (`graph: "registry"`), assets that reach those files through the asset graph are listed too, with `line: 0` and `via` naming the file that names the key. `defined_in` lists the locale files that define it. |
| `editor.loc_pseudo { on? }` | Pseudo-localization (spec § 1.8) of the viewport: the edit world's runtime `Localization` now, the play world's while the panel draws. Answers `{ pseudo, viewport_localization }`; `viewport_localization` is `false` when no world has a runtime `Localization`. |
| `editor.loc_export { locale, format?, only?, path? }` | Write `locale`'s translator file: `format` `po` (default) or `xliff`, `only` `all` (default), `untranslated` or `stale`, to `path` under the project (default `.regia/loc/<locale>.po` or `.xlf`). The same bytes as `regia loc export`. Answers `{ file, locale, format, only, entries, skipped_attributes, skipped_terms, tm_pre_filled, tm_near }`. |
| `editor.loc_import { path, locale?, dry_run? }` | Read a returned PO or XLIFF file (the format is read from its content; `locale` overrides its `Language`). Answers `{ file, format, locale, imported, added, changed, missing, skipped, warnings, refused, files, written, undo_depth }`: `added` are keys the locale had no real translation for, `changed` keys whose translation changes, `missing` source keys still untranslated after the import, `files` the files it writes. With `dry_run: true` nothing is written. Otherwise the files are written as one undo step, the same bytes as `regia loc import`. |

| `editor.loc_compile { locales?, strict?, out? }` | Validate the project's locales and write the shipping bundles (`loc/<locale>.ftl` and `loc/index.ron`) under `out` (default `<project>/build`), with the same library call as `regia loc compile`: the same bytes. `locales` picks the locales to ship (default: those of `localization.ron`, else every locale); their fallback chains and the source locale ship too. `strict: true` fails on warnings too. Answers `{ ok, strict, dir, locales, errors, warnings, findings: [{ code, severity, locale, key, file, line, message }] }`. A failed validation writes nothing and answers `ok: false` with the findings (it is a result, not an error). |
| `editor.loc_set_comment { key, text }` | Set a key's translator context (the comment above its message). Answers `{ key, file, changed, context, undo_depth }`. One undo step; the same text again changes nothing. |
| `editor.preview_locale { locale? }` | Set the preview language of the edit viewport's UI and of play: `ui.set_locale` on both worlds. `source` (or an empty string) resets; omitted reports. Answers `{ locale, source, locales, edit_world, shown }`: `locale` is the pick (`null` for Source), `shown` the locale the edit world's runtime `Localization` now has. The play world follows the next time the editor draws. Changes no file. |
| `editor.loc_variants { search?, only_missing?, page?, page_size? }` | Localized asset variants (see [Localized asset variants](#localized-asset-variants)): one row per asset that has a per-locale replacement, `{ base, base_exists, present, missing }` (the target locales that have and lack one), and `coverage: [{ locale, variants, bases, percent }]` per target locale. `search` matches the base path (case-insensitive); `only_missing: true` keeps the rows that lack a locale. Answers `{ source, locales, total, page, pages, page_size, rows, coverage }`. |
| `editor.loc_variant_create { path, locale }` | Make `locale`'s variant of the asset at `path` (`assets/...`): a copy at `assets/localized/<locale>/<path below assets>`, the path the runtime loads for that locale, with a `.meta` that keeps the base's importer and settings under a new id. Answers `{ variant, base, locale, meta, undo_depth }`. One undo step removes the copy, its `.meta` and the folders it made. |
| `editor.loc_keys { search?, limit? }` | The keys a text field can show (see [Keys in text fields](#keys-in-text-fields)): `keys: [{ key, value, source_text, text }]`, sorted by key, where `value` is the field value that shows the key (`loc:<key>`) and `text` its text in the preview locale. `search` matches the key, the source text or the text (case-insensitive). `limit` is 1..=500 (default 200). Answers `{ source, locale, total, truncated, keys }`. |
| `editor.loc_key_new { text, key? }` | Make a key from a text: `key = text` is appended to the source locale's `main.ftl` (else its first file; created when the locale has none). Without `key`, one is made from the text (lowercase words joined by `-`, at most 32 characters, `-2`, `-3`, ... while taken). Answers `{ key, value, file, locale, created, viewport, undo_depth }`; `viewport` is whether the edit world's runtime `Localization` took the message. One undo step. |
| `editor.loc_key_pick { entity, component, path?, key }` | Set a text field (a `String` in a component) to `loc:<key>`, the key picker's edit. Answers `{ entity, component, path, before, value, key, locale, text, viewport_text, undo_depth }`: `text` is the key's text in the preview locale, `viewport_text` what the edit world's runtime `Localization` resolves the key to (`null` without one). One undo step. |
| `editor.loc_text_pick { x?, y?, world?, jump?, enabled? }` | The text picker (see [Text picker](#text-picker)). `enabled` turns the viewport hover picker on or off. `x` and `y` (together, UI window pixels) read the runtime UI text there in `world` (`edit` or `play`; default `play` while a session runs, else `edit`). An edit pick answers at once; a play pick is read on the next editor frame (`pending: true`): call again without a point to read it. `jump: true` selects the pick's first key in the panel. Answers `{ enabled, pending, pick, jumped }`; `pick` is `null` or `{ world, entity, name, x, y, text, localized, locale, source_locale, keys: [{ key, args, source, translation }] }`, and `jumped` is `null` or `{ key, locale, page }`. View state: no file, no undo step. |

## What an edit writes

`editor.loc_set` rewrites only the edited entry, and every other byte of the file stays the same:

- When the locale defines the key, its definition that the runtime uses (the last one, files in name order) is changed
  in its own file. Its value lines are replaced; attributes (`.title = ...`) and other comments stay. The
  `# TODO translate` marker is removed. Outside the source locale, the `# regia-source: <hash>` line of the current
  source text is updated, or added directly above the message, so the entry leaves the `stale` filter.
- When the locale lacks the key, the message is appended to the locale's file named like the source file that defines
  it (`fr/main.ftl` for a key of `en/main.ftl`), which is created when absent (`created: true`).
- A draft of the key in that locale is removed in the same step: the text just written is the reviewed one.
- A multi-line `text` becomes a multi-line value (continuation lines indented by four spaces). Line endings follow the
  file.

The write is atomic (a temporary file, then a rename) through the same writer `regia loc gather` and `regia loc import` use.
Each set, and each gather that writes, is one step on the editor's undo stack: `editor.undo` writes the old bytes back
(or removes a file the step created), and `editor.redo` writes the new ones again. If the file was changed on disk after
the step, undo leaves it alone and the panel reports `loc_panel_conflict`. Writing the same text again changes nothing
and adds no step (`changed: false`).

A translation that drops or adds a `$variable`, or lacks a plural variant the locale needs, is written with a warning
(`warnings: [{ code: "loc_variable_mismatch" | "loc_plural_missing", message }]`); `regia loc validate` reports the same.

## Drafts

A machine translation, or a person's text nobody has checked, is a **draft** (ADR-16755). Drafts are Fluent files of
their own at `localization-drafts/<locale>/<file>.ftl` in the project root. That directory is outside `assets/`, so the
runtime, `regia loc compile`, the cook and `regia package` never read it: a draft cannot ship by accident. Commit the
directory with the project. Each entry carries two marker comments:

```text
# regia-draft: machine
# regia-source: 1f0c9a3be2d47765
menu-quit = Quitter
```

- `editor.loc_draft_set` writes one. The panel shows the cell as `draft` when the locale has no reviewed text;
  otherwise the reviewed text stays in the cell and `draft` rides along. Coverage never counts a draft as translated.
- **Promote draft** (`editor.loc_draft_promote`) is the review: the text moves into the locale's catalog under
  `assets/localization/<locale>/`, written as `editor.loc_set` writes it, and the draft is removed. To ship a corrected text, edit
  it and **Apply** (`editor.loc_set`); that removes the draft too.
- A draft made against another source text is stale. Promoting it answers `loc_panel_draft_stale` unless
  `allow_stale: true` (**Promote stale draft** in the panel).
- A draft written by hand with attributes (`.tooltip = ...`) is not promoted in part (`loc_panel_draft_attributes`):
  move that entry by hand.
- Importing a returned PO or XLIFF file writes reviewed text and leaves drafts alone. Discard them after the import.

An entry with a `# regia-draft:` marker inside `assets/localization/` counts as a draft as well: `regia loc compile`, `regia package`, the
exports and the coverage leave it out. Only a run that reads the loose `.ftl` files (play in the editor, `regia run`)
shows it, so keep drafts in the drafts directory.

## Export and import

The Exchange row has a locale picker (the target locales), a format picker (`po`, `xliff`), a filter (`all`,
`untranslated`, `stale`), then the export file and **Export**, then the import file and **Import…**. Each file is a
path under the project or an absolute path with its own **…** picker (a save dialog for Export, an open dialog for
Import), so choosing a returned translation file never changes where Export writes (ADR-7716). The agent methods
already keep them apart: `editor.loc_export { path }` is where it writes, `editor.loc_import { path }` what it reads.

- **Export** writes the locale's file (the export field, or `.regia/loc/<locale>.po` / `.xlf` when it is empty). The text is
  built by `regia_asset_pipeline::loc_exchange::export`, the function `regia loc export` calls, so the bytes are the
  CLI's: source references from the gather scan, translation-memory pre-fills and near-match notes, the same header.
- **Import…** reads the import file (it stays disabled while the field is empty) and plans the import without writing (`loc_exchange::plan_import`, as
  `regia loc import --dry-run`). The report lists the keys it **adds**, **changes** and the source keys still
  **missing**, and every skipped entry with its reason (`loc_po_stale`, `loc_variable_mismatch`, ...). **Apply**
  writes `imported.ftl` (and `gathered.ftl` when matching placeholders are removed) as one undo step; **Cancel** drops
  the plan. A file for another locale is refused (`loc_po_language_mismatch`) and nothing is written.
- A locale's `.ftl` files merge in name order and the last definition wins at run time, so a hand-written `main.ftl`
  (it sorts after `imported.ftl`) hides an imported key it defines with another text. The import still writes the key,
  and the report adds a warning `loc_import_shadowed` (`key`, and the file and line that win) for each such key the
  import adds or changes; the key report (`added`, `changed`) already follows what the runtime shows, so the key is in
  neither list. Edit or remove the definition in the later file to let the imported text through (ADR-10239).

Undo writes the files' old bytes back (or removes an `imported.ftl` the import created).

## Compile

**Compile** (next to **Gather**; **Strict** makes warnings fail it too) runs `regia_asset_pipeline::loc_exchange::compile_bundles`,
the function `regia loc compile` and `regia package` call: the validator over every locale (parse errors, variable
mismatches, plural variants, the dialogue and glossary checks), then one normalized bundle per shipped locale and
`loc/index.ron` with each bundle's content hash. The bundles are written atomically under `<project>/build/loc`. A
failing validation writes nothing. The panel lists each finding with its file and line as a link; the link opens the
file at that line in your code editor (the `code.editor_command` preference, as the Output Log's links do). Because
the bundles are what a packaged game loads (`Localization::load_bundles`), a test loads them and compares every key in
every shipped locale with the runtime that reads the loose `.ftl` files: the texts are equal.

## Translator context

A key's **context** is what a translator needs to know that the text does not say: where it appears, what a variable
stands for. It is the `#` comment lines directly above the message in the Fluent file, leaving out the tool markers
(`# source: file:line`, `# TODO translate`, `# regia-source: <hash>`, `# regia-draft: <origin>`, and `##` group comments). A leading `note:` is
dropped (`# note: shown in the pause menu` reads as `shown in the pause menu`). The grid's **context** column shows it;
click a context cell (or select any cell) and edit it in the **Context for translators** box under the grid, then
**Apply context**. The panel writes one `# note: <line>` per line of text directly above the message in the **source**
locale's file, keeps the tool markers above it and every other byte of the file, and pushes one undo step.

Exports carry the context: each line is a PO extracted comment (`#. note: <line>`) and an XLIFF note
(`<note category="regia">note: <line></note>`), after the `variables:` line, so the translator's tool shows it.

## Preview language

The **Preview language** drop-down in the main toolbar, next to the play controls, lists **Source** and the project's
locales. A pick runs `ui.set_locale` on the runtime `Localization` of the edit world (the viewport's UI) and of the play
world, and the editor keeps both on the pick every frame, so a play session started later shows it too. **Source** puts
both back on the project's source locale (a running play session on the next editor frame, also when Source comes from
`editor.preview_locale`) and leaves the game free to choose its own again. The pick is a session
setting: it writes no file and is not undoable. While a locale other than the source previews, the **text** and **loc
key** fields of localized nodes in the UI Designer are read-only (a translation is on screen; edit the source text with
Source previewing). The picker is a drop-down with a text label, reachable and operable from the keyboard.

## Localized asset variants

An asset can have a replacement per locale at `assets/localized/<locale>/<path>`, the path the runtime's asset loader
tries first for that locale (`regia_asset::localized`). The panel's **Localized asset variants** section scans
`assets/localized/` (only that folder, on **Scan variants** and after each change, never per frame) and lists each asset that has
at least one variant with the target locales it has and lacks, plus a coverage bar per locale (variants made out of
assets that have any). **Make <locale>** on a missing locale copies the asset there. The Content browser's asset menu has
**Localized variants**, which lists the locales and makes the missing ones the same way.

A variant gets its own `.meta` (a new id, the base's importer and settings) so it imports like the base. Moving or
renaming an asset (Content browser, `editor.move_asset`, `editor.rename_asset`) moves its variants along in the same
undo step; those methods answer `moved_variants: [{ locale, path }]`.

## Keys in text fields

A text field in the Inspector whose value is `loc:<key>` shows the key's text in the preview locale below the field
(or a note that the project has no such key) and a **Keys...** button. The button, and the field's context menu
(right-click or Shift+F10), open a key picker: a search box and a list of keys with their texts; a pick sets the field
to `loc:<key>`. For a field holding plain text, the context menu also has **Make a localization key from this text**:
it appends a new key with that text to the source locale's file and sets the field to the key, as one undo step. The
viewport's runtime `Localization` takes the new key at once. Undo restores the file and the field; the runtime keeps
the message until the panel or play reloads the files.

The picker reads the panel's cached table and reads the files again only when the panel re-reads them, the project
changes, or the preview locale changes.

## Text picker

With **Text picker** on (a viewport pane's **UI preview** menu, see [Viewport UI preview](editor-ui-preview.md), or
`editor.loc_text_pick { enabled: true }`), hovering runtime UI text in a viewport pane, in edit or in play, picks it: the
topmost laid-out node under the pointer that carries text, by the same hit rule the UI's own pointer input uses. The
pane's point maps onto the world's UI window (window size over pane size). A floating **Text picker** panel shows the
node, the text as shown and, for each localized span, its key, the source text (the key in the project's source
locale, with the node's Fluent arguments) and the shown translation (the key in the locale the world shows); a locale
that does not define the key shows **(not defined)**. A literal text says it has no key. The pick stays when the
pointer leaves the text, so the panel's buttons can be reached. **Show in Localization** clears the panel's filters
and search, turns to the key's page, selects its cell in the preview language (else the source locale) and brings the
panel forward. Closing the floating panel turns the picker off. All of it is view state: no file, no undo step.

The edit world shows runtime UI only when the game's plugins lay it out there; with no laid-out UI an edit pick finds
nothing (`pick: null`).

## Errors

Errors are `invalid_params` (or `not_found` for the `*_not_found` codes) with `data.reason`:

| Code | When |
|---|---|
| `loc_panel_no_project` | No project is open. |
| `loc_panel_bad_config` | `localization.ron` does not parse. |
| `loc_panel_io_failed` | A localization file or directory cannot be read or written. |
| `loc_panel_locale_not_found` | `locale` is not one of the project's locales. |
| `loc_panel_key_not_found` | Neither the locale nor the source locale defines `key`; for `editor.loc_set_comment`, the source locale does not; for `editor.loc_key_pick`, the project defines no such key; for a text-picker jump, no locale defines the picked key. |
| `loc_panel_bad_key` | `key` is not a Fluent message id. |
| `loc_panel_empty_text` | `text` is empty. |
| `loc_panel_bad_text` | `text` is not one valid Fluent value (a parse error, or a line that would start an attribute or another message). |
| `loc_panel_bad_filter` | `filter` is not one of the six names, or the export's `only` is not `all`, `untranslated` or `stale`. |
| `loc_panel_draft_not_found` | A key of `editor.loc_draft_promote` or `editor.loc_draft_discard` has no draft in the locale; nothing was written. |
| `loc_panel_draft_stale` | `editor.loc_draft_promote` without `allow_stale`: the source text changed after the draft was made; nothing was written. |
| `loc_panel_draft_source_locale` | The locale is the source locale, which has no drafts. |
| `loc_panel_draft_bad_origin` | `editor.loc_draft_set`'s `origin` is not `machine` or `human`. |
| `loc_panel_draft_attributes` | `editor.loc_draft_promote`: the draft has attributes, which a promotion would lose; nothing was written. |
| `loc_panel_bad_ratio` | `long_ratio` is below 1. |
| `loc_panel_bad_page` | `page` is past the last page, or `page_size` (`limit` for `editor.loc_keys`) is outside 1..=500. |
| `loc_panel_no_locales` | Gather found no locale directory. |
| `loc_panel_gather_failed` | A conversation file does not parse. |
| `loc_panel_conflict` | (Undo or redo, on the panel's error line) a file changed on disk since the step. |
| `loc_panel_bad_format` | The export's `format` is not `po` or `xliff`. |
| `loc_panel_bad_locale` | The export's `locale` is not a locale tag (ASCII letters, digits, `-`, `_`); for `editor.loc_variant_create`, `locale` is the source locale or not a target locale of the project. |
| `loc_panel_export_failed` | The export cannot be built: the locale is the source locale, or the source locale has no files. |
| `loc_panel_import_failed` | The file is not PO or XLIFF, has no `Language` and no `locale` was given, or the localization cannot be read. |
| `loc_panel_import_refused` | The file was refused (its `Language` is not the import's locale); nothing was written. |
| `loc_panel_no_import` | (Panel) Apply without a planned import. |
| `loc_panel_compile_failed` | Compile could not run: a localization file cannot be read, the source locale has no files, or a bundle cannot be written. (A failed validation is not this error; it answers `ok: false`.) |
| `loc_panel_variant_exists` | `editor.loc_variant_create`: the locale's variant of that asset exists already. |
| `loc_panel_bad_path` | `editor.loc_variant_create`: `path` is outside `assets/`, under `assets/localized/`, or not a file path. |
| `loc_panel_not_found` | `editor.loc_variant_create`: no asset at `path`. |
| `loc_panel_key_exists` | `editor.loc_key_new`: the source locale defines `key` already. |
| `loc_panel_not_text` | `editor.loc_key_pick`: the field at `component`/`path` is not a `String`. |
| `loc_panel_not_playing` | `editor.loc_text_pick` asked for a `play` pick with no play session running. |
| `loc_panel_bad_point` | `editor.loc_text_pick` got only one of `x` and `y`, or a value that is not finite. |
| `loc_panel_bad_world` | `editor.loc_text_pick`'s `world` is not `edit` or `play`. |
| `loc_panel_no_pick` | `editor.loc_text_pick` `jump: true` with no localized text picked. |

## Example

```json
{"method": "editor.loc_table", "params": {"locale": "fr", "filter": "untranslated"}}
{"method": "editor.loc_set", "params": {"key": "menu-quit", "locale": "fr", "text": "Quitter"}}
{"method": "editor.loc_usages", "params": {"key": "menu-quit"}}
{"method": "editor.undo", "params": {}}
{"method": "editor.loc_set_comment", "params": {"key": "menu-quit", "text": "Button in the pause menu"}}
{"method": "editor.loc_draft_set", "params": {"key": "menu-quit", "locale": "de", "text": "Beenden", "origin": "machine"}}
{"method": "editor.loc_table", "params": {"locale": "de", "filter": "draft"}}
{"method": "editor.loc_draft_promote", "params": {"locale": "de", "keys": ["menu-quit"]}}
{"method": "editor.loc_draft_discard", "params": {"locale": "fr", "keys": ["menu-quit"]}}
{"method": "editor.loc_compile", "params": {"strict": true}}
{"method": "editor.preview_locale", "params": {"locale": "fr"}}
{"method": "editor.preview_locale", "params": {"locale": "source"}}
{"method": "editor.loc_variants", "params": {"only_missing": true}}
{"method": "editor.loc_variant_create", "params": {"path": "assets/ui/logo.png", "locale": "de"}}
{"method": "editor.loc_keys", "params": {"search": "start"}}
{"method": "editor.loc_key_new", "params": {"text": "Open the gate!"}}
{"method": "editor.loc_key_pick", "params": {"entity": 4294967301, "component": "Sign", "path": "label", "key": "menu-start"}}
{"method": "editor.loc_text_pick", "params": {"x": 640, "y": 360, "world": "edit", "jump": true}}
```

The panel's tests (`crates/regia_editor/src/loc_panel/tests.rs`) run these steps on a fixture project with the source
locale `en` and the targets `fr` and `de`.

Creating a variant checks its base's sidecar path as well as the asset paths. A sidecar symlink outside the
project is `loc_panel_bad_path`; no copy or undo entry is created.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.loc_export {"locale": "<locale>"}
editor.loc_gather
editor.loc_import {"path": "<path>"}
editor.loc_pseudo
```
