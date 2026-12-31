# Script Font Coverage (agents)

ADR-15348. Full regional CJK (`ja`, `zh-Hans`, `zh-Hant`, `ko`) and Indic (`hi`, `mr`, `ne`, `bn`,
`as`, `ta`, `te`, `kn`, `ml`, `gu`, `pa`) font coverage for the Regia Editor and runtime game UI
ships as an **optional OFL-1.1 font pack** (`font-packs/script-coverage/`), not compiled into the
base binary.

- **Editor installation:** Install or remove the pack from the Localization panel's Script Font
  Pack bar, or via `editor.script_fonts`. Installed fonts load immediately into the editor's egui
  fallback chain (ordered for the active editor language) and the viewport's `TextSystem`.
- **Selective export:** `regia package` inspects a project's shipping locales and copies only the
  pack fonts, OFL-1.1 license texts, `NOTICES.md`, and a trimmed `pack.ron` required by those
  locales into `assets/fonts/script-pack/`. Projects with Latin-only locales pull zero pack fonts.
  When required pack fonts are missing at export time, packaging logs a clear install message.
- **Runtime startup:** `UiPlugin` automatically loads an exported `assets://fonts/script-pack/pack.ron`
  (works on desktop, Android APK, and web) or the user-installed pack on desktop hosts, switching
  `TextSystem` to pack-first locale fallback chains (`ja` -> `Noto Sans CJK JP`, `zh-Hans` ->
  `Noto Sans CJK SC`, `zh-Hant` -> `Noto Sans CJK TC`, `ko` -> `Noto Sans CJK KR`, `hi` ->
  `Noto Sans Devanagari`, `bn` -> `Noto Sans Bengali`, `ta` -> `Noto Sans Tamil`, etc.).
- **Indic complex shaping and CJK line breaking:** Shaping runs through cosmic-text / harfrust with
  all GSUB/GPOS tables intact (verifying conjunct formation for Devanagari, Bengali, and Tamil) and
  UAX #14 CJK line breaking (punctuation prohibitions and spaceless ideograph wrapping).

## Methods

### `text.font_coverage`

Read-only (`read` permission). Evaluates per-locale font fallback, optional pack installation
status, shaped probe glyph coverage, and Indic conjunct shaping against the running `TextSystem`
without permanently mutating the text system's active locale.

Parameters:

| Parameter | Type | Required | Meaning |
|---|---|---|---|
| `locale` | string | yes | BCP 47 locale tag (e.g. `"ja"`, `"zh-Hans"`, `"zh-Hant"`, `"ko"`, `"hi"`, `"bn"`, `"ta"`, `"en"`), up to 64 bytes. |
| `text` | string | no | Optional probe string (at most 4,096 characters). Defaults to a built-in representative string for `locale`. |

Result: `{ locale, scripts, fallback_chain, pack_id, pack_required, pack_installed, required_pack_fonts, loaded_pack_fonts, missing_pack_fonts, probe_text, covered, glyph_count, missing_glyphs, missing_codepoints, fonts_used, indic_conjunct_shaped, message }`.

- When `locale` requires optional pack fonts that are not loaded, `pack_installed` is `false`,
  `missing_pack_fonts` lists the missing families, and `message` contains a clear human-readable
  install instruction naming `script-coverage` and the missing font family.
- When `locale` is an Indic locale, `indic_conjunct_shaped` is `true` when zero glyphs are missing
  and complex shaping reduced conjunct code points into fewer glyphs (`null` for non-Indic locales).

Errors:

| Code | Meaning |
|---|---|
| `ui_not_installed` | The running app has no `TextSystem` (`UiPlugin` not installed). |
| `bad_locale` | `locale` is missing, empty, non-string, or exceeds 64 bytes. |
| `bad_text` | `text` is not a string. |
| `text_too_long` | `text` exceeds 4,096 characters. |

### `editor.script_fonts`

Editor extension (`assets` permission, mutating when `action` is `"install"` or `"uninstall"`).
Inspects, installs, or uninstalls the optional CJK and Indic OFL script font pack in the editor.

Parameters:

| Parameter | Type | Required | Meaning |
|---|---|---|---|
| `action` | `"status"` \| `"install"` \| `"uninstall"` | no | Operation to run (default `"status"`). |
| `locale` | string | no | Optional locale tag to check required/missing pack fonts on `"status"`. |
| `source_dir` | string | no | Override source directory containing `pack.ron` for `"install"`. |
| `install_dir` | string | no | Override destination installation directory (defaults to `REGIA_SCRIPT_FONT_PACK_DIR` or user data directory). |

Errors:

| Code | Meaning |
|---|---|
| `bad_action` | `action` is not `"status"`, `"install"`, or `"uninstall"`. |
| `bad_locale` | `locale` is empty or not a string. |
| `bad_path` | `source_dir` or `install_dir` is empty or not a string. |
| `script_pack_source_missing` | Source directory (`font-packs/script-coverage`) could not be located. |
| `script_pack_install_dir_unavailable` | No user data directory is available and `install_dir` was omitted. |
| `script_pack_install_failed` | Pack validation or file copy failed. |
| `script_pack_uninstall_failed` | Removing the installed pack directory failed. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`).

```json
text.font_coverage {"locale": "bn"}
editor.script_fonts {"action": "status", "locale": "ta"}
```
