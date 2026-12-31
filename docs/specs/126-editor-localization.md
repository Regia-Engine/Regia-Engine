# 126 — Editor UI localization

Status: spec (ADR-10171, proposed). Plan: v0.8 area F, item P-038 (project decision 4; the plan's default keeps it in,
Appendix A E-15). Builds: `v08-editor-l10n-keys` (8046), `v08-editor-l10n-keys-b` (8047), `v08-editor-l10n-runtime`
(8048). Crates: `regia_editor` (all three lanes), `regia_ui` (one additive function in 8048, § 8.3).

The editor's own interface (menus, panels, dialogs, tooltips, the status bar, the command palette) is shown in the
user's language. The game's text is already localized by the runtime (`specs/18` § 6, `specs/36`,
`docs/specs/content-data.md` § 1); this spec reuses that system for the editor and adds no content format.

## 1. Goals and non-goals

Goals, all in v0.8:

1. Every user-visible editor string is behind a stable key (§ 3, § 5).
2. The catalog is the runtime localization format and loader: Fluent `.ftl` text loaded into a
   `regia_ui::localization::Localization` (§ 4). No new format enters format batch 3 (§ 4.4).
3. English is the source catalog, generated from the code, never hand-edited (§ 6).
4. A live language switch: no restart, the next frame shows the new language (§ 7).
5. Pseudo-locales for layout tests: accented text about 40 % longer (`en-XA`), key display (`en-XD`) and a
   right-to-left test locale (`ar-XB`) (§ 8).
6. Right-to-left mirroring where egui allows it, with a list of what it does not allow (§ 9).
7. CJK and other scripts through the editor's existing font fallback chain (ADR-8589), checked per catalog (§ 10).
8. Plural and number formatting through the runtime's CLDR rules and `NUMBER()` (§ 11).
9. The agent surface `editor.set_language`, `editor.get_language`, `editor.l10n_missing_keys` (§ 12).
10. A ratchet lint for un-keyed literals in label calls that only moves down (§ 13).

Non-goals in v0.8 (§ 17 has the full list): shipped translations other than English and German (`de` ships from v0.9, ADR-13552; other languages stay parked, § 18),
readable right-to-left sentences (egui 0.36 shapes a run but does not order runs, § 9.3), localized agent responses, localized log lines and file
formats, localized numeric input in drag values and sliders. All remaining items are parked (§ 17).

## 2. Terms

- **Key**: a Fluent message identifier naming one editor string, `ed-…` (§ 5.3).
- **Source text**: the English text written at the call site next to the key (§ 5.1).
- **Catalog**: one locale's `editor.ftl` (§ 4.2).
- **Editor localization**: the editor's own `Localization` instance, separate from the project's (§ 4.1).
- **Site**: one call in editor code that puts text on screen (a label, button, heading, tooltip, window title, …).
- **Un-keyed site**: a site whose text argument starts with a string literal or `format!("…")` (§ 13.1).

## 3. What gets a key, and what never does

### 3.1 Keyed

Every string the editor draws for a person to read, in non-test code under `crates/regia_editor/src`:
labels, button and menu texts, headings, window and dock-tab titles, tooltips (`on_hover_text`,
`on_disabled_hover_text`), hint texts of text fields, checkbox and radio texts, collapsing-header titles, combo box
item texts written in code, status-bar and toast texts, empty-state texts ("No selection"), confirmation dialogs,
the command palette's categories and titles, the preferences window's categories, labels and descriptions, panel
titles, menu items, and the accessible names the editor sets with `a11y_audit::name`, `glyph_button`,
`bare_checkbox` and `spoken_only` (a screen reader speaks the user's language). The string entry points
the first scan found beyond those are keyed too (ADR-10186, ADR-10226): `ComboBox::from_label`,
`a11y_audit::named_drag_value` (the spoken name of a drag value), `a11y_audit::warning_glyph` (the spoken name of a
warning mark), `small`, `colored_label`, `selected_text` and `on_hover_text_at_pointer`. The menu bar's titles,
submenu titles, dock-tab titles and the palette's rows are keyed through tables (§ 5.2).

### 3.2 Never keyed (stays as written)

These are identifiers or data; translating them would break files, scripts or the protocol:

1. **Agent protocol text.** Method names, parameter names, error codes, error messages and every field of an agent
   response stay English and unchanged. An existing response field that carries a label (for example
   `editor.menu_list` items, `editor.command` titles, `editor.prefs_get` labels) keeps the source text. A method
   may add a `label_localized` field next to it later; that is not in v0.8.
2. **Persisted and compared strings.** Panel ids (`Panel::id`), action ids (`agent_parity` `ACTIONS`), command ids
   (`CommandDef::id`), preference keys, layout names the user typed, theme names, file names, asset paths,
   extension ids, keymap chord text written to `editor_keymap.ron`.
3. **User and project data.** Entity names, asset names, component and field names read through reflection,
   level names, the project's own localization keys and text (the Localization panel shows them as they are).
4. **Log lines** (`tracing` events and the Output Log's messages from systems), panic and crash text, and
   messages produced off the editor's main thread (§ 7.6).
5. **Glyph-only strings**: a literal with no letter outside `{…}` placeholders (`"▾"`, `"×"`, `"…"`, `"{}"`,
   `"{:.2}"`, `"#"`) (§ 13.2).
6. **Verbatim technical tokens** marked at the site with a trailing `// l10n: verbatim` comment: file
   extensions (`.ui.ron`), API and format names (`glTF`, `KTX2`, `HDR`, `RGBA`), keyboard key names inside a chord
   (`Ctrl+Shift+P`; the modifier names are a § 17 limit), SI unit symbols (`ms`, `m/s`).

## 4. The catalog

### 4.1 Format and loader: the runtime's

The catalog is Fluent (`.ftl`), the engine-native localization format (`specs/12` § 4a lists `.ftl` under
`.ui.ron`/`UiTheme`), loaded with `regia_ui::localization::Localization::new` and `add_locale`. Everything the
runtime gives a game, the editor gets unchanged: the fallback chain (`fallback_chain`: `pt-BR` → `pt` → the source
locale `en`), plural selects routed through Regia's CLDR table (`REGIA_PLURAL`), `NUMBER()` and `DATETIME()`
(`loc_format`), the pseudo transform (`set_pseudo`), key display (`set_key_display`), `self_name` (a language's
name in itself, for the picker), `coverage` and `validate` (`loc_check`).

**Every catalog defines `locale-name`**, the language's own name in that language (`locale-name = English`,
`locale-name = Français`): `Localization::self_name` reads it, and the language picker and `editor.get_language`
(`available[].name`, § 12.2) show it. The runtime does not provide it: a catalog without the message has no self
name, and the picker would show only the tag. The generator writes `locale-name = English` into the English catalog
(it is the one message that is not an `ed-…` key), a translation writes its own name, an override that lacks it is
listed by `editor.l10n_missing_keys` (`missing`, § 12.3), and the test `every_catalog_defines_its_own_name` fails a
shipped catalog that lacks it. Pseudo-locales (§ 8) show their tag as the name.

The editor localization is **its own instance**, not the `Localization` resource of the editor world. That
resource is the project's game text (the Localization panel and `loc_panel::set_pseudo` change it); the two never
mix, and switching the editor's language never changes the game's and the reverse.

### 4.2 Paths

| What | Path | Who writes it |
|---|---|---|
| English source catalog | `crates/regia_editor/l10n/en/editor.ftl` | the generator (§ 6), never by hand |
| A shipped translation | `crates/regia_editor/l10n/<tag>/editor.ftl` | a translator; none shipped in v0.8 (§ 18); `de` ships from v0.9 (ADR-13552), each line under a `# regia-source:` hash of its English text, restamped by `REGIA_L10N_RESTAMP=1` |
| Test fixtures | `crates/regia_editor/tests/fixtures/l10n/<tag>/editor.ftl` | tests only (`ja` for the CJK test, `fr` for the switch test); never shipped |
| A user's override | `<user config>/regia/l10n/<tag>/editor.ftl` (`editor_prefs::user_config_dir`) | a translator at work |
| Ratchet baseline (removed) | `crates/regia_editor/l10n/unkeyed-baseline.txt` | deleted when the bar reached zero (§ 13.4, ADR-13552) |

Shipped catalogs are compiled into the editor binary with `include_str!` through one table,
`regia_editor::l10n::SHIPPED_CATALOGS: &[(&str, &str)]` (tag, text); a test (§ 14,
`every_catalog_dir_is_shipped`) checks the table lists exactly the directories under `crates/regia_editor/l10n/`.
Embedding means packaging, the Android/desktop split and the editor-only rule (AGENTS.md § 5) need nothing new:
the editor is desktop-only and the catalogs live in its crate.

### 4.3 One file per locale (KI-AU-010)

The runtime merges a locale's files in name order and a later file wins (spec 36 § 3; KI-AU-010 records that an
imported key also defined in a later file never shows). The editor avoids the problem by construction:

1. A catalog is **exactly one file**, `editor.ftl`. The loader reads no other file name in a locale directory.
2. An override **replaces** the embedded catalog of its locale as a whole; it is never merged with it. A key the
   override lacks falls back along the chain (to `en`), as any missing key does.
3. A key defined twice in one file is a finding (`loc_check`'s duplicate finding, "the later one wins"), reported by
   `editor.l10n_missing_keys` as `duplicates` and failed by `editor_catalogs_have_no_duplicate_keys` for every
   shipped catalog.

So the editor's behavior does not depend on whether `v08-ki-ui-designer` (8101) changes the runtime's merge rule
for KI-AU-010; if it does, the editor is unaffected because it never has two files.

A translation exchanged through PO or XLIFF uses the existing exchange (`regia_asset_pipeline::loc_exchange`,
ADR-7677) pointed at the editor catalog; its import writes the target's `editor.ftl` (the override path, or the
crate path for a shipped translation), never an `imported.ftl` beside it. The exchange code is reused; wiring a
Localization panel button for editor catalogs is not in v0.8 (§ 17).

### 4.4 Why no new format

| Need | Covered by |
|---|---|
| Messages, plurals, variables, comments for translators | Fluent `.ftl` (existing) |
| Source locale and fallback edges | Fixed in code: source `en`, chain = the tag's parents then `en`. No `localization.ron` for the editor |
| Language preference | A new key `appearance.language` in the existing `editor_prefs.ron` `values` map (format `editor-prefs` v1 is a key/value map; a new key is not a shape change, and an older editor keeps unknown keys as it does today) |
| Catalog list | Compiled into the binary (§ 4.2); the override directory is scanned at start-up and on a switch |
| Ratchet baseline | Test data read only by a test, like `agent-parity-allow.ron`; not an asset, project or user file, and not in `format-hashes.ron` |

Nothing here is read by a game, cooked, packaged or migrated, so format batch 3 gets no editor-localization row.

## 5. Keys in code

### 5.1 The macro

`regia_editor::l10n` (new module `crates/regia_editor/src/l10n.rs`) exports:

```rust
/// Resolves an editor string now, in the editor's language: `tr!("ed-outliner-empty", "No entities")`,
/// or with arguments `tr!("ed-outliner-selected", "{ $count } selected", count = n)`.
#[macro_export]
macro_rules! tr { ($key:literal, $en:literal $(, $name:ident = $value:expr)* $(,)?) => { … } }

/// A string that is not shown yet (a table entry, a const): `ed_str!("ed-prefs-reset", "Reset")`.
#[macro_export]
macro_rules! ed_str { ($key:literal, $en:literal) => { $crate::l10n::EdStr { key: $key, en: $en } } }

/// One editor string: its key and its English source text. `Copy`, usable in `const` tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdStr { pub key: &'static str, pub en: &'static str }

impl EdStr {
    /// The text in the editor's language (§ 7.3), with `args` (each formatted with `Display`).
    pub fn text(self) -> String;
    pub fn text_with(self, args: &[(&str, &dyn std::fmt::Display)]) -> String;
}
```

- `tr!` returns `String`, which every egui text-taking call accepts (`impl Into<WidgetText>`), so a site changes
  from `ui.button("Save")` to `ui.button(tr!("ed-prefs-panel-save", "Save"))` and nothing else.
- Both literals are required to be string literals (the macro's `literal` fragments, plus a compile-time check in
  the macro body that `$key` starts with `ed-`, written as a `const _: () = assert!(…)` on the bytes).
- Arguments become Fluent variables. A number argument formats with `Display`; `Localization::resolve` passes a
  canonical number (`"3"`, `"-1.5"`) to Fluent as a number, so plural selects work (§ 11).
- The source text is Fluent pattern syntax: `{ $name }` placeables, select expressions with `\n` before each
  variant (Fluent requires variants on their own lines), and `{"{"}` for a literal brace.

### 5.2 Table-derived keys

Tables that already hold a stable id and English text keep their English and derive the key from the id, so no
public struct changes type:

| Table | Module (lane) | Key | Field |
|---|---|---|---|
| `editor_layout::BUILT_IN_PANELS` via `Panel::title` | `editor_layout`, `shell` (8047, § 15.2) | `ed-panel-<id>` | the tab title; `Panel::title` stays English, `Panel::display_title()` (new) is localized |
| `agent_parity` `ACTIONS` (label column) | `agent_parity` (8046) | `ed-action-<id>` | the label the `action_*` helpers draw |
| `command_palette` `COMMANDS` and `panel_commands()` | `command_palette` (8047) | `ed-command-<id>` and `ed-command-category-<category>` | title, category |
| `editor_prefs::PREFS` | `editor_prefs` (8046) | `ed-pref-<key>-label`, `ed-pref-<key>-description`, `ed-pref-category-<category>` | label, description, category |
| `menus::menu_tree` labels and `MENUS` | `menus` (8047) | `ed-menu-<menu>` (a menu or submenu title: `menus::MENUS`, `menus::SUBMENUS`; a title that is the label of a registered action uses that action's `ed-action-<id>`) | the drawn text of a menu title |
| `shell::Panel` instances (`outliner#1` …) | `shell` (8047) | `ed-panel-<id>` (`outliner-1`) | the tab title |
| `workspaces::BUILT_IN_WORKSPACES` | `workspaces` (8047, ADR-10226, ADR-10810) | `ed-workspace-<id>-title`, `ed-workspace-<id>-description` | the switcher row, the closed switcher, the View ▸ Workspace item and its tooltip (`BuiltInWorkspace::title_text`, `description_text`); `title` and `description` stay English for `editor.workspace_list`; a user or extension workspace shows its own name |
| `chrome_color_vision::CHOICES` | `chrome_color_vision` (8046, ADR-10810) | `ed-color-vision-<label>` | the View ▸ Color Vision entry (`ColorVisionChoice::label_text`); `label` stays English for `editor.color_vision`'s `choices` |

`<id>` is the id with every character that is not `[a-z0-9]` replaced by `-` (`view.show_navigation` →
`view-show-navigation`), and `<category>` the lowercased category with spaces as `-`. Each derived key is resolved
with `l10n::table_text(key: &str, en: &'static str) -> String`, which behaves as `tr!` but takes a runtime key.
A menu item's text is its action's `ed-action-<id>` (the item helpers draw `EditorAction::label_text`), so a
menu item needs no key of its own; `ed-menu-<action id>` of the table above is that same key. `CommandDef` gets
`category_text()` and `title_text()` (the palette draws them; `title` and `category` stay English for `editor.command`
and the keymap); a palette row that an extension brings (not in `command_palette::entries()`) shows its own text.
The generator (§ 6) enumerates these tables in Rust, not by text scan. Another table found while keying gets a row
here through the change's ADR (same scheme, `ed-<table>-<id>[-<field>]`).

### 5.3 Key grammar and ownership

- Grammar: `^ed-[a-z0-9]+(-[a-z0-9]+)*$`, at most 64 bytes. (A Fluent identifier also allows `_`; the editor does
  not use it.)
- Code keys: `ed-<module>-<slug>`, where `<module>` is the **top-level module** of the file (the first path
  component under `src/`, `.rs` dropped, `_` → `-`): `outliner_folders.rs` → `ed-outliner-folders-…`,
  `anim/graph.rs` → `ed-anim-…`. `<slug>` is short lowercase words from the English (`ed-outliner-empty`).
  Table keys use the reserved prefixes of § 5.2 (`ed-panel-`, `ed-action-`, `ed-command-`, `ed-pref-`, `ed-menu-`)
  instead.
- A key is stable once merged: it is in the code as a literal, so a later English edit keeps the key (and a
  shipped translation goes stale through the `# regia-source:` hash, § 6.3). Rename a key only when the meaning
  changes.
- The same key may appear at several sites only with the same source text; two sites with one key and different
  English fail `editor_key_has_one_source_text`.

## 6. The English catalog is generated

### 6.1 The generator

The generator is a test target, `crates/regia_editor/tests/l10n_catalog.rs`:

- `english_catalog_is_complete`: scans every non-test `.rs` file under `crates/regia_editor/src` for `tr!(` and
  `ed_str!(` calls (a small tokenizer that understands normal, escaped and raw string literals, line and nested
  block comments, and skips `#[cfg(test)]` items and files named `tests.rs` or `*_tests.rs`), adds the table keys of
  § 5.2, renders the catalog (§ 6.2) and compares it byte for byte with `crates/regia_editor/l10n/en/editor.ftl`.
  Fails with the first differing key and the refresh command. This is the "every key used has an English entry,
  no unused entries" check.
- `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog` writes the file (tmp + rename) instead.
- `editor_key_has_one_source_text`, `editor_keys_are_well_formed` (grammar and module prefix of § 5.3) and
  `english_source_texts_parse` (each source text is a valid Fluent pattern; the file loads in `Localization` with
  no error) run in the same target.

### 6.2 Layout of the generated file

```ftl
# Generated by `REGIA_L10N_UPDATE=1 cargo test -p regia_editor --test l10n_catalog`. Do not edit.
# Source: crates/regia_editor/src (docs/specs/126-editor-localization.md § 6).

# outliner.rs
ed-outliner-empty = No entities
ed-outliner-selected = { $count ->
    [one] { $count } entity selected
   *[other] { $count } entities selected
}
```

- Messages sorted by key (byte order), so the two key lanes touch disjoint regions and the file merges cleanly.
- Above each message a `# <file>` comment with the first site's path relative to `src/` (no line numbers: they
  would churn on every edit). An optional translator note is a `// l10n-note: …` line directly above the site;
  the generator copies it as a second `# ` comment line.
- Multi-line source text is written with four-space continuation indentation; a text that starts or ends with a
  space is wrapped in `{" "}` placeables so Fluent keeps it.
- Deterministic: the same sources give the same bytes on every host (no paths outside the crate, LF endings).

### 6.3 Translations go stale, not wrong

A translated catalog records the English it was made from with the runtime's `# regia-source: <hash>` comment
(`loc_po`); when the generated English changes, `coverage` reports the message as stale and the old translation
still shows until updated. `editor.l10n_missing_keys` lists stale keys (§ 12.3).

## 7. Runtime

### 7.1 Where it lives

`l10n::EditorL10n` holds the editor's `Localization`, the selected tag, the direction (§ 9), the text cache
(§ 7.3) and the start-up source (§ 7.4). It lives in a `thread_local!` of the thread that runs the egui pass
(`EditorShell::ui` inside `Context::run_ui`: the editor's main thread, or the test's own thread headless). A
thread-local (not a process-wide static) keeps parallel tests apart: every test thread starts in `en` and a switch
in one test is invisible to the others. Accessors: `l10n::with(|l| …)`, `l10n::language() -> String`,
`l10n::direction() -> Direction`, `l10n::generation() -> u64`.

The agent drains requests in a `PreUpdate` system, which the ECS executor may run on another thread, so agent
handlers never touch the thread-local. Two world resources connect them: `l10n::EditorLanguageState` (a mirror the
shell writes at the end of each pass: selected tag, direction, pseudo flags, generation, the available and failed
catalogs, the missing-key lists of § 12.3 for the selected language) and `l10n::EditorLanguageRequest` (a pending
switch the handler writes and the shell applies at the **start** of its next pass, before any label is drawn).
`editor.set_language` validates the tag against the mirror's `available` list, so its errors are immediate; its
result describes the language the next pass will draw.

### 7.2 Loading

At editor start-up (and in `EditorL10n::default()` for headless tests): load `en` from the embedded catalog, then
every other shipped catalog, then every override directory that holds an `editor.ftl` (replacing a shipped one of
the same tag, § 4.3). A catalog that does not parse is left out with a `tracing::warn!` and listed by
`editor.get_language` (`failed`); the editor still starts. `en` always loads (it is generated and tested).

### 7.3 Resolution and cache

`tr!`/`EdStr::text`/`table_text` call `Localization::resolve(key, args)` on the editor localization. If the key
resolves nowhere in the chain (a stale override, a development build ahead of its catalog), the **source text**
is formatted instead (through a scratch `en` bundle built from the source text) and the key is counted for
`editor.l10n_missing_keys` (`unresolved`); the editor never shows a `⟦key⟧` marker to a user.

Cost: egui redraws every label every frame and may run the UI twice per frame. Calls without arguments hit a
per-thread `HashMap<&'static str, String>` that is cleared when the localization generation moves, so a steady
frame formats nothing with Fluent. Calls with arguments hit a second per-thread map keyed by the key and the
`Display` text of each value (each value followed by its byte length, built in a reused buffer), cleared with the
first and emptied whenever it would pass 1,024 entries, so a label redrawn with the same values formats once and a
cache hit allocates only the returned `String` (ADR-10833: a per-frame `Vec` of owned argument strings plus a Fluent
format per call put the procedural graph panel over its allocation ceiling). A counter `l10n::fluent_formats()`
(monotonic, per thread) lets a test check this without timing (§ 14, `steady_frame_formats_nothing`,
`steady_arguments_format_once`).

### 7.4 Choosing the language at start-up

First source that names a loaded catalog wins, each matched with `locale_startup::match_loaded` (exact tag, then its
parents, ignoring case):

1. `--editor-language <tag>` on the editor's command line.
2. The environment variable `REGIA_EDITOR_LANGUAGE`.
3. The preference `appearance.language` (`PrefKind::Text { max: 35 }`, because the loaded tags are known only at
   run time: `system` or a BCP 47 tag, checked by `editor_prefs`' validation the way `CUSTOM_THEME_PREF` is;
   default `system`; the Preferences window draws it as a picker over the loaded tags).
4. The OS locale (`regia_platform::LocaleHints::os`), when the preference is `system`.
5. `en`.

The winner and its source are reported by `editor.get_language`. `source` reuses the runtime's
`locale_startup::LocaleSource::name` spellings, so one agent vocabulary covers the game and the editor: `flag` (1),
`environment` (2), `settings` (3), `os` (4), `project` (5, the last-resort default, as in the runtime), or `agent`
after an agent switch (ADR-11458).

### 7.5 Live switch

`EditorL10n::set_language(tag)` calls `Localization::set_locale` (or `set_pseudo`/`set_key_display` for the
pseudo-locales, § 8), which moves the generation; the cache clears; the next egui pass draws every label in the
new language. No restart, no font reload (the fallback chain already holds every script, § 10), no layout reset.
Caches keyed by text elsewhere in the editor (egui's galley cache, the command palette's fuzzy index, the
inspector's row labels) rebuild because their text changed; the command palette rebuilds its search index when
`l10n::generation()` moves (8048 adds that check).

The Preferences window's Language row and `editor.set_language { persist: true }` write `appearance.language`;
`editor.set_language` without `persist` changes only the running editor (as a runtime agent switch writes nothing
back, ADR-1618).

### 7.6 Strings made off the main thread

Jobs (asset imports, bakes, packaging) run on worker threads whose thread-local is the default `en`. A job that
reports text for the UI returns an `EdStr` plus arguments (or a key and arguments) and the panel resolves it on
the main thread. Jobs that return plain `String`s today keep them in v0.8 (they are mostly error text from
libraries); the ratchet does not see them (they are not label calls), and § 17 lists them.

## 8. Pseudo-locales

The language picker shows these only when the preference `appearance.language_test_locales` (bool, default false)
is on; the agent can always select them.

### 8.1 `en-XA`: accented and longer

`regia_ui::pseudo::PSEUDO_LOCALE`. The editor selects `en` and calls `Localization::set_pseudo(true)`: every
ASCII letter becomes an accented look-alike, each text run grows by `PSEUDO_EXPANSION_PERCENT` (40) and the whole
message is bracketed (`pseudo::wrap`), so a clipped end shows. Placeables keep their real values (formatted
numbers and dates are real, `loc_format`). This is the layout test locale (§ 14,
`pseudo_locale_has_no_clipped_labels`).

### 8.2 `en-XD`: keys

`regia_ui::loc_pseudo::KEY_LOCALE`; `Localization::set_key_display(true)`: every label shows its key. For
screenshots in bug reports and for finding which key a label uses.

### 8.3 `ar-XB`: right-to-left test locale

A locale generated at load time from the English catalog by a new pure function
`regia_ui::loc_pseudo::pseudo_bidi_source(ftl: &str) -> Result<String, UiError>` (8048, additive): every text
element of every message is reversed by grapheme cluster; placeables, variant keys and attributes are untouched.
Loaded as an ordinary locale `ar-XB` (`BIDI_PSEUDO_LOCALE`). Its primary language is `ar`, so
`captions::is_rtl_locale` makes it right-to-left and the editor mirrors (§ 9). Because egui draws characters in
logical order, the reversed English reads right to left on screen while numbers in placeables stay left to right,
which is how a bidi renderer shows numbers inside right-to-left text. It tests mirroring and alignment only; real
right-to-left text is § 9.3. The function is general (a game can use it for its own UI tests) and gets a
`docs/provenance.md` row.

## 9. Right-to-left

### 9.1 Direction

`l10n::direction()` is `Rtl` when `captions::is_rtl_locale(selected)` (`ar`, `he`, `fa`, `ur`, and `ar-XB`), else
`Ltr`. Code that lays out reads it; nothing else changes with it.

### 9.2 What is mirrored (egui allows it)

| Element | How | Lane |
|---|---|---|
| Menu bar | items in reverse order, starting at the right edge (`Layout::right_to_left`) | 8048 |
| Status bar and panel toolbars | the row's layout direction flips; spacers keep their meaning (leading/trailing) | 8048 |
| Label alignment | labels and headings align to the right edge (`Layout::top_down(Align::Max)` in the shell's panel frame) | 8048 |
| Inspector rows | label column on the right, value on the left (`egui::Grid` columns drawn in reverse order) | 8048 |
| Side panels of the default layout | the default dock layout is built mirrored (left and right splits swapped) when the language is right-to-left at **Reset layout** time | 8048 |
| Disclosure and arrow glyphs | `▸` ↔ `◂` and `→` ↔ `←` where they mean "forward"/"open" (one helper, `l10n::forward_glyph()`) | 8048 |
| Tooltip and popup anchoring | anchored to the right of the pointer target | 8048 |

### 9.3 What egui 0.36 does not allow (listed limits)

Read from epaint 0.36.2's text layout (MIT/Apache-2.0): it splits a text into runs by **font face** and shapes
each run with `harfrust` after `guess_segment_properties()` (direction and script guessed per run); runs are then
placed left to right in logical order, and glyphs are mapped back to characters assuming clusters only increase
(its own comments note that bidi is not handled yet). Hence:

1. **Per-run shaping works, run order does not.** One run of one RTL script (a single Arabic or Hebrew word, drawn
   from the `regia_ui:` Arabic or Hebrew subset face) is joined and drawn in visual order. But a space, a digit or a
   Latin letter comes from another face (the theme or Inter face), so it starts a new run, and runs are placed left
   to right: a multi-word Arabic or Hebrew label shows its **words in left-to-right order**, and mixed RTL/LTR text
   is not reordered per the Unicode Bidirectional Algorithm (UAX #9). Arabic, Persian, Urdu and Hebrew editor
   catalogs are therefore not readable as sentences and none ships.
2. **Caret, selection and hit-testing inside an RTL run** are unreliable (the glyph-to-character mapping expects
   increasing clusters). 8048's `rtl_run_layout_is_recorded` lays out one Arabic word and one two-word Arabic label
   headless and records what egui does (glyph order, which run each word lands in, no panic) so a later egui can be
   compared against it.
3. **Text editing**: `TextEdit` caret movement, selection and input are left to right only.
4. **No mirrored glyph forms** (paired brackets are not swapped per UAX #9 § 3.4 / BidiMirroring).
5. **User dock layouts** are not mirrored (a mirrored copy would fight the user's own drags); only the default
   layout is built mirrored (§ 9.2).
6. **egui_dock tab strips** keep left-to-right tab order inside a strip.
7. **Scroll bars** stay on the right side.
8. **Drag values, sliders and combo boxes** keep egui's left-to-right drawing.
9. **Not mirrored on purpose** (a design choice, not a limit): the 3D viewport, node-graph canvases (material
   graph, logic graph, state trees, behavior trees, procedural graph: they show data flow), timelines and curve
   editors (time runs left to right), color pickers, and the gizmo.

When egui orders runs by UAX #9 (or Regia pre-orders them: an editor-side pass that computes bidi levels and hands
egui the runs in visual order, with each RTL run's characters left logical for harfrust; it would make
`unicode-bidi`, already in `Cargo.lock` through another crate, a direct dependency), a follow-up removes items 1, 2
and 4 from this list and an RTL translation can ship. That pass is not v0.8. `editor.get_language` reports
`rtl_text_supported: false` until then.

## 10. Fonts and CJK

The editor's font table (`theme::font_definitions`, ADR-8589) already appends the runtime UI's embedded script
subsets (`regia::ui::text::embedded_font_data`: Arabic, Hebrew, Devanagari, Thai, Chinese, Japanese kana, Korean)
behind every theme font. Editor localization adds no font and no font loading at switch time.

- **Coverage check**: `editor_catalogs_have_glyphs` builds a `loc_glyphs::FontChain` from the same font list
  `add_fallback_fonts` installs (one shared function, so the check and the editor cannot drift) and runs
  `loc_glyphs::check_glyphs` over every shipped catalog and the `ja` test fixture. A `GLYPH_MISSING` finding fails
  the test; the fix for a real translation is a larger embedded subset (a `regia_ui` font change, recorded in
  that change's ADR), never a per-editor font.
- **Rendering check**: `cjk_label_renders_with_the_fallback_font` (8048) selects the `ja` fixture and draws one
  label whose text is kana and kanji. (a) egui's `Fonts::has_glyphs` for the proportional family is true for the
  text with the editor's font table and false with the `regia_ui:` CJK face removed from it, so the fallback face is
  the one drawing. (b) Pixel test: the label's rectangle in an `editor.capture_panel` PNG has ink (pixels differing
  from the panel background) and differs from the same capture made with the CJK face removed (which draws egui's
  replacement boxes). No golden image.
- **Line breaks**: epaint 0.36 breaks at spaces and also before or after a CJK character, and it does not start a
  line with a closing bracket, small kana or `、` `。` (its own line-start prohibition list). That is enough for
  editor labels; line-end prohibitions (no line ending with an opening bracket) are not applied (§ 17).

## 11. Plural and number formatting

- **Plurals**: a count is a Fluent variable with a plural select in the source text; the runtime routes it through
  Regia's CLDR table (`plural`, ADR-1466), so every catalog's own categories apply (`one`/`other` in English,
  `one`/`few`/`many`/`other` in Polish). Rule for the key lanes: never build a plural by `if n == 1` in Rust or by
  appending `s`; one message with a select.
- **Numbers in labels**: a number shown inside a label is passed as an argument and written `{ NUMBER($n) }` when
  grouping or fraction digits matter (`{ NUMBER($bytes, maximumFractionDigits: 1) }`); a bare `{ $n }` shows the
  canonical number. Sizes, counts and durations in labels follow this.
- **Not localized**: numbers inside `DragValue`, `Slider` and text fields keep egui's formatting (`.` decimal
  point, no grouping), because parsing localized input back is not in v0.8 (§ 17). Dates and times in the editor
  (version history, autosave lists) use `DATETIME()` with the editor's UTC offset when a contributor touches them;
  otherwise they stay ISO 8601, which is readable everywhere.
- **Lists**: "a, b and c" through `loc_format::format_list` where a label joins names; the key lanes may leave a
  `join(", ")` of user data as it is (data, § 3.2).

## 12. Agent surface

Book page `book/agents/editor-localization.md`, rows in `book/COVERAGE.md`'s method table, methods registered in
`regia_editor::l10n::methods()` (8048). Error codes are lowercase.

### 12.1 `editor.set_language`

Params: `{ "language": "<tag>", "persist": false }`. `language` is a loaded tag, a parent of one (`fr-CA` picks
`fr` when only `fr` is loaded, `match_loaded`), `system`, or a pseudo-locale (`en-XA`, `en-XD`, `ar-XB`).
`persist: true` writes the preference `appearance.language`.

Result: `{ "language": "<selected tag>", "previous": "<tag>", "direction": "ltr"|"rtl", "pseudo": bool,
"key_display": bool, "generation": <u64>, "persisted": bool }`, where `generation` is the value the switch will
reach (the mirror's generation plus one; a switch to the language already selected changes nothing and returns
the current generation). The next egui pass applies it (§ 7.1); a caller that screenshots waits with `play.wait_until`
on a `resource` condition over `EditorLanguageState`'s `generation` (the resource derives `Reflect` for that), or
polls `editor.get_language` until its `generation` equals the returned one.

Errors: `l10n_unknown_language` (no loaded catalog matches; `data.available` lists the tags),
`l10n_bad_language_tag` (not a BCP 47 tag), `l10n_pref_write_failed` (persist asked and the preferences file could
not be written; the switch itself happened and `data.language` says so).

### 12.2 `editor.get_language`

Params: `{}`. Result: `{ "language", "direction", "pseudo", "key_display", "generation", "source":
"flag"|"environment"|"settings"|"os"|"project"|"agent" (§ 7.4), "rtl_text_supported": false, "available": [ { "tag", "name"
(the language's own name, `self_name`), "direction", "origin": "embedded"|"override"|"generated", "coverage_percent"
} ], "failed": [ { "tag", "error" } ] }`. Pseudo-locales are listed with `origin: "generated"`.

### 12.3 `editor.l10n_missing_keys`

Params: `{ "language": "<tag>" }` (default: the selected language). Result: `{ "language", "keys": <number of English
keys>, "missing": [key] (no message in the language itself; it shows the fallback), "stale": [key] (§ 6.3),
"placeholder_mismatch": [key] (`$variables` differ from English), "duplicates": [key] (§ 4.3), "unresolved":
[key] (used by the running code but in no catalog of the chain, § 7.3), "unknown": [key] (in the catalog, not in
English) }`. For `en` and the pseudo-locales every list is empty on a correct build (`missing_keys_reports_nothing`).
Errors: `l10n_unknown_language`.

### 12.4 Protocol rule for scripts

Responses never change language (§ 3.2). An agent script that matches visible text (screenshots, `expect` on
AccessKit names) pins the language first with `editor.set_language { "language": "en" }`, or matches by id or by
key (`en-XD`). The existing editor agent tests run in `en`, the default of a test thread, and are unaffected.

## 13. The ratchet lint

### 13.1 What counts

`crates/regia_editor/tests/l10n_ratchet.rs`, test `unkeyed_literals_are_zero` (was `unkeyed_literals_do_not_grow`
while the baseline of § 13.3 existed). It scans non-test code under
`crates/regia_editor/src` (same tokenizer and test-code rule as § 6.1) for calls whose text argument starts with a
string literal or with `format!("`:

- methods `label`, `button`, `small_button`, `heading`, `checkbox`, `radio`, `radio_value`, `selectable_label`,
  `selectable_value`, `toggle_value`, `menu_button`, `collapsing`, `on_hover_text`, `on_disabled_hover_text`,
  `hint_text`, `weak`, `strong`, `monospace`, `link`, `hyperlink_to`, `text` (slider/drag-value suffix);
- methods `small`, `colored_label` (second argument), `selected_text` and `on_hover_text_at_pointer`;
- constructors `RichText::new`, `Window::new`, `CollapsingHeader::new`, `Button::new`, `Label::new`,
  `Checkbox::new`, `SelectableLabel::new`, `ComboBox::from_label`;
- the editor's own helpers that take display text: `a11y_audit::{name, glyph_button, bare_checkbox, spoken_only,
  warning_glyph}` (spoken-name argument) and `a11y_audit::named_drag_value` (its name argument), `toast`/status helpers (8046 lists the exact helper names it finds in the
  first commit's ADR paragraph and adds them here through that ADR).

The argument position is the first text parameter (for `checkbox`/`radio_value`/`selectable_value` the second or
third argument, after the `&mut` value or the compared value).

### 13.2 What is exempt

A literal with no Unicode letter outside `{…}` placeables (§ 3.2 item 5), and a site with a trailing
`// l10n: verbatim` comment on the same line (§ 3.2 item 6). The verbatim comment is counted separately and listed
in the test's failure output so a reviewer sees them; a contributor adds one only for § 3.2 item 6 tokens.

### 13.3 The baseline (removed)

Removed with ADR-13552, when every module's count was 0; kept here for history. `crates/regia_editor/l10n/unkeyed-baseline.txt` was: one line per top-level module with un-keyed sites,
`<module> <count>`, sorted by module; a module absent from the file has a bar of 0. The test fails when a
module's count is **above** its line (a new literal) and also when it is **below** (the bar must come down in the
same commit, so progress cannot slide back). The failure prints both lists and the refresh command.

### 13.4 Updating

`REGIA_L10N_RATCHET_UPDATE=1 cargo test -p regia_editor --test l10n_ratchet` rewrites the file with the current
counts but **refuses** (fails without writing) when any count is above the file's: the update can only lower the
bar. The first commit of 8046 creates the file from the base's counts (about 3,370 sites by `git grep` at
4cf3c2caa, an upper bound because it includes `#[cfg(test)]` code); the bar reaches 0 for 8046's modules at the
end of 8046, for 8047's at the end of 8047, and 8048 deletes the baseline file and turns the test into "no
un-keyed site anywhere" (`unkeyed_literals_are_zero`, the whole-workspace lint wired into the editor tests).
Done (ADR-13552): the file and its update mode are gone; `REGIA_L10N_RATCHET_LIST=<path>` still writes every counted site
to that file as a tab-separated row.

### 13.5 The other half: the leak check

The ratchet sees literals at call sites, not text built elsewhere (a `match` returning `&'static str` that a panel
then draws). The pseudo-locale catches those at run time: `pseudo_locale_leaves_no_plain_text` (8048) draws every
built-in panel under `en-XA` and lists drawn text runs that contain an ASCII letter outside the pseudo brackets
and are not on the test's data allowlist (entity names and asset paths of the test level, numbers, the
`// l10n: verbatim` tokens). Each listed text is a bug for the owning module's lane, fixed in 8048.

## 14. Tests

Every test fails on 4cf3c2caa (the module, macro or method does not exist, or the bar is not met) and passes
after its lane. Names are exact.

| Test | Target | Lane | Proves |
|---|---|---|---|
| `tr_resolves_the_selected_language`, `tr_falls_back_to_source_text`, `steady_frame_formats_nothing`, `ed_str_is_const` | `regia_editor` lib, `l10n::tests` | 8046 (infra) | § 5.1, § 7.3 |
| `english_catalog_is_complete`, `editor_key_has_one_source_text`, `editor_keys_are_well_formed`, `english_source_texts_parse` | `tests/l10n_catalog.rs` | 8046 (infra), kept green by 8047 | § 6 |
| `unkeyed_literals_do_not_grow` | `tests/l10n_ratchet.rs` | 8046 (infra), bar lowered by 8046 and 8047; replaced by `unkeyed_literals_are_zero` (ADR-13552) | § 13 |
| `every_catalog_dir_is_shipped`, `editor_catalogs_have_no_duplicate_keys` | `tests/l10n_catalog.rs` | 8046 (infra) | § 4.2, § 4.3 |
| `every_catalog_defines_its_own_name` | `tests/l10n_catalog.rs` | 8047 | § 4.1 (`locale-name`) |
| `every_menu_title_has_a_key`, `menu_titles_resolve_to_their_english_in_en` | `menus::tests` | 8047 | § 5.2 |
| `the_menu_bar_draws_the_same_labels_after_keying` | `tests/l10n_panels_pixels.rs` | 8047 | § 15.3 |
| `panels_a_m_are_pixel_identical_after_keying` | headless capture, § 15.3 | 8046 | no visible change |
| `panels_n_z_are_pixel_identical_after_keying` | headless capture, § 15.3 | 8047 | no visible change |
| `language_switch_is_live` | `tests/l10n_runtime.rs` (agent) | 8048 | § 7.5: load the `fr` fixture as an override, capture the Outliner, `editor.set_language fr`, one frame, capture again: text differs, no restart, same window, generation +1 |
| `pseudo_locale_has_no_clipped_labels` | `tests/l10n_runtime.rs` | 8048 | § 8.1: every `BUILT_IN_PANELS` panel drawn under `en-XA` at 1920×1080, `a11y_audit::clipped_text(.., 0.5)` empty (same harness as `tests/theme.rs` `clipped_main_panels`) |
| `pseudo_locale_leaves_no_plain_text` | `tests/l10n_runtime.rs` | 8048 | § 13.5 |
| `rtl_test_locale_mirrors_the_shell` | `tests/l10n_runtime.rs` | 8048 | § 9.2: under `ar-XB` the menu bar's first item is right of its last, inspector labels sit right of values |
| `rtl_run_layout_is_recorded` | `tests/l10n_runtime.rs` | 8048 | § 9.3 items 1-2: egui's layout of one Arabic word and a two-word label, recorded (no panic, glyph and run order asserted as egui 0.36 does it) |
| `pseudo_bidi_source_reverses_text_only` | `regia_ui` lib, `loc_pseudo::tests` | 8048 | § 8.3 |
| `cjk_label_renders_with_the_fallback_font`, `editor_catalogs_have_glyphs` | `tests/l10n_runtime.rs` | 8048 | § 10 |
| `plural_and_number_follow_the_language` | `l10n::tests` | 8048 | § 11 with the `fr` and a `pl` fixture message |
| `missing_keys_reports_nothing` | `tests/l10n_runtime.rs` (agent) | 8048 | § 12.3 for `en`, `en-XA`, `ar-XB` |
| `set_language_errors_are_coded` | `tests/l10n_runtime.rs` (agent) | 8048 | § 12.1 codes |
| `unkeyed_literals_are_zero` | `tests/l10n_ratchet.rs` | 8048 | § 13.4 |
| `command_palette_reindexes_on_switch` | `command_palette::tests` | 8048 | § 7.5 |
| `side_panels_fit_their_minimum_width_in_every_language` | `tests/l10n_runtime.rs` | ADR-16755 | § 8.1 at the narrowest pane: both side panels at the dock's minimum pane width, in every shipped catalog and `en-XA`, leave nothing past the pane's edge and need no sideways scroll bar; offenders are listed by language, panel and state |

## 15. The build split

### 15.1 Sequencing

8046 and 8047 are released together after this spec. **8046's first commit is the infrastructure** (`l10n.rs`
with `tr!`/`ed_str!`/`EdStr`/`table_text`, the generator and ratchet test targets, an empty-but-valid generated
`en/editor.ftl`, the baseline from the base's counts, the agent-parity normalization of § 15.4), subject line
starting `feat(editor-l10n): infra`, pushed within the change's first hour. 8047 merges that commit from
`origin/lane/sprint-v08-editor-l10n-keys` before keying (it may key against a local copy of the infra commit while
waiting, then rebase onto it). Neither work item hand-merges `en/editor.ftl` or `unkeyed-baseline.txt`: after any merge,
regenerate (`REGIA_L10N_UPDATE=1 …`, `REGIA_L10N_RATCHET_UPDATE=1 …`). 8048 starts after both report. (The baseline and
its update mode are gone since ADR-13552; `REGIA_L10N_RESTAMP=1` restamps shipped translations.)

### 15.2 Which lane keys which module

Every top-level module under `crates/regia_editor/src` (339 entries at 4cf3c2caa: `.rs` files and directories,
`bin/` included) belongs to exactly one lane:

- **8046** (`v08-editor-l10n-keys`): every module whose name starts with `a`-`m`, except the five below. 158
  modules, about 1,789 sites.
- **8047** (`v08-editor-l10n-keys-b`): every module whose name starts with `n`-`z`, plus `about`, `command`,
  `command_palette`, `import_dialog` and `menus` (the menu bar, the command palette and dialogs). Context menus are
  keyed with the module that draws them; the menu bar, the status bar (`shell_status`), the shell (`shell`,
  including dock-tab titles through `Panel::display_title`) and the save dialog (`save_all_dialog`) fall in 8047
  by letter. 181 modules, about 1,585 sites.

The full module list with each module's lane and site count is in the spec work item's report
(`reports/sprint-v08-spec-editor-localization.md`); a module added after 4cf3c2caa follows the letter rule. Key
prefixes follow modules (§ 5.3), so a key's owner is visible: `ed-<module>-…` of an `a`-`m` module is 8046's.
Table keys (§ 5.2) belong to the lane of the table's module.

### 15.3 "No visible change" captures

Each key lane captures five panels headless through `regia_agent` (`editor.capture_panel`) at 1280×800 on its base
and on its head, in `en`, and compares the PNG bytes (identical, no tolerance). 8046: `inspector`, `content`,
`anim_graph`, `material_graph`, `localization`. 8047: `outliner`, `preferences`, `project_settings`, `ui_designer`,
`viewport` (with its toolbar), plus the menu bar's drawn items (the shell test path
`agent_parity::record_menus`, whose drawn labels must equal the base's). A difference is a bug in the keying (wrong source text), never a re-capture.

### 15.4 Agent parity allowlist

`agent-parity-allow.ron` keys each site by its trimmed source line (`text`). Rewriting `ui.button("Save")` to
`ui.button(tr!("ed-…", "Save"))` would change thousands of keys. The infra commit makes the parity scanner
normalize a `tr!("<key>", "<en>"…)` or `crate::tr!(…)` argument back to `"<en>"` before it builds a site's `text`,
so keying a site leaves its allowlist row unchanged (unit test `tr_call_text_normalizes_to_its_source_text` in
`tests/agent_parity_scan.rs`). Sites whose line rustfmt rewraps get refreshed rows
(`REGIA_AGENT_PARITY_UPDATE=1 …`) with the same `class` and `via`; a lane never reclassifies a row while keying.

## 16. Performance

- Steady frame: zero Fluent formats for argument-free labels (`steady_frame_formats_nothing`, a counter) and for
  labels whose argument values did not change (`steady_arguments_format_once`); the procedural graph panel's
  steady-frame allocation ceiling (`tests/procgen_panel_budget.rs`) holds with the panel keyed.
- Switch: one `set_locale` plus a cache clear; the first frame after a switch formats each visible label once.
- `tracing` span `editor_l10n_resolve_args` around argument formatting (it can run per frame); no span on cache
  hits.
- Memory: the English catalog is about 3,500 short messages (well under 1 MB of text); each loaded language holds
  one Fluent bundle.

## 17. Not in v0.8 (known limits)

Each limit below is parked under O-SPECOUT (ADR-10625); limit 1 also waits on the owner's answer to § 18 question 1:

1. Shipped translations beyond English and German (`de` ships from v0.9, ADR-13552; other languages stay parked, § 18).
2. Readable right-to-left sentences (run ordering) and the other egui limits of § 9.3.
3. Localized agent responses (§ 3.2) and localized log lines.
4. Localized numeric input (drag values, sliders, text fields), § 11.
5. CJK line-end prohibitions (epaint applies line-start ones only), § 10.
6. Modifier key names in shortcuts (`Ctrl`, `Shift`) stay English; macOS symbols are unchanged.
7. Text made off the main thread that is a plain `String` today (§ 7.6).
8. A Localization-panel button to export and import the editor's own catalog (the CLI exchange works on the files
   today, § 4.3).
9. Editor extension panels (`ext:<id>`) key their own text with their own catalogs; the extension API for that is a
   later item. Built-in panels are complete.

## 18. Questions for the owner

1. **Which languages ship, and who translates?** The machinery ships in v0.8 with English and the test locales.
   A translation is content work (a translator or a service per language). The plan proposes none for v0.8 and the
   five most requested at v1.0 (`de`, `fr`, `es`, `ja`, `zh-Hans`), chosen when the owner has the translators.
   Right-to-left languages wait for § 9.3.
2. **Default language for a new install**: the OS locale (`system`, this spec) or always English until the user
   picks one. The spec's default is `system`; with no translation shipped the two are the same in v0.8.

## 19. Provenance and sources

- Fluent syntax and message model: Project Fluent, "Fluent Syntax Guide" (https://projectfluent.org/fluent/guide/)
  (the variant-per-line rule of § 5.1). The runtime already uses `fluent-bundle`/`fluent-syntax`; no new dependency.
- Plural categories: Unicode CLDR, UTS #35 Part 3 § 5 (https://unicode.org/reports/tr35/tr35-numbers.html#Language_Plural_Rules),
  through Regia's `plural` table (ADR-1466).
- Bidirectional text and mirroring: Unicode UAX #9 (https://unicode.org/reports/tr9/); W3C, "Structural markup and
  right-to-left text in HTML" (https://www.w3.org/International/questions/qa-html-dir); Material Design,
  "Bidirectionality" (https://m2.material.io/design/usability/bidirectionality.html) for what to mirror and what not
  (media timelines, graphs).
- Pseudo-localization: general localization practice; Android developer documentation, "Test your app with
  pseudolocales" (https://developer.android.com/guide/topics/resources/pseudolocales) for the `en-XA`/`ar-XB` tag
  convention. The reversal function (§ 8.3) and the character table (`pseudo.rs`) are Regia's own.
- Ratchet lint, generated source catalog, key scheme, thread-local resolution and cache: Regia's own design
  (composition of the existing runtime localization, the agent-parity scan pattern of ADR-7307 and the editor font
  chain of ADR-8589).
