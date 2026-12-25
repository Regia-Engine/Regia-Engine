# Design tokens and contrast gate (agents)

Editor themes and game-UI themes share one three-tier design token model (`ADR-15346`):

1. **Primitives** (`primitives`): raw palette colors, radii, spacing steps, control target heights,
   border widths, type sizes, motion durations and font family names.
2. **Semantic aliases** (`semantic`): named roles (`surface.panel`, `text.primary`, `accent.signal`,
   `status.danger`, `radius.control`, `spacing.item_x`, `type.body`, ...) that reference primitives
   or other semantic tokens using `@key` or OKLab color operations (`lighten`, `darken`, `alpha`,
   `mix`).
3. **Per-mode overrides** (`modes`): mode tables such as `dark`, `light`, `high-contrast` and
   `amoled` that override any primitive or semantic token without duplicating the rest of the file.

One RON file (`*.tokens.ron`, `format_version: 1`) holds one theme and all of its modes. Built-in
files:

- `crates/regia_editor/assets/themes/regia-brand.tokens.ron` (`regia-brand`): `dark` (Piercing
  Graphite, the default editor look, pixel-identical to the prior built-in look), `amoled` (AMOLED
  Night), `light` (Paper) and `high-contrast` (WCAG AAA).
- `crates/regia_ui/assets/themes/regia-ui.tokens.ron` (`regia-ui`): `dark`, `light`,
  `high-contrast` and `light-high-contrast`, matching the runtime `.theme.ron` set.

## Hot reload and UI designer integration

The editor watches `.tokens.ron` files under `<project>/assets/ui/themes/` and
`<user config>/regia/themes/` (`DesignTokenRegistry`). When a watched file changes on disk, the
editor re-parses and resolves every mode: a valid file swaps in live on the next frame (updating
both the editor chrome and runtime `UiThemes`); a broken edit (syntax error, unknown `@alias` or
reference cycle) logs a warning and keeps the last good tokens active.

The UI designer and Theme panel share the same token model: `.tokens.ron` files in
`assets/ui/themes/` materialize each mode as a selectable theme (`<name>` and `<name>-<mode>`) in
the UI designer preview, and `ThemePanel::open_path` / `ThemePanel::to_design_tokens` read and
project game-UI themes through `regia_ui::design_tokens::DesignTokenFile`.

## Methods

| Method | What it does |
|---|---|
| `editor.theme_tokens { action?, theme?, mode?, key?, tier?, prefix?, reload? }` | Lists or resolves design tokens for a loaded theme and mode, returning each token's tier, authored expression, `@alias` resolution chain and resolved value. |
| `editor.theme_contrast_report { theme?, mode?, level?, only_failing?, reload? }` | Evaluates WCAG 2.x contrast for every text/background and icon/background semantic pair across one or all modes (`4.5:1` normal text, `3:1` large text and icons at `aa`; `7:1` / `4.5:1` / `3:1` at `aaa`). |

### `editor.theme_tokens`

| Param | Type | Meaning |
|---|---|---|
| `action` | string | `"list"` (default) or `"resolve"`. |
| `theme` | string | Loaded theme name (default: active theme, e.g. `"regia-brand"` or `"regia-ui"`). |
| `mode` | string | Mode name (`"dark"`, `"light"`, `"high-contrast"`, `"amoled"`); defaults to the active or default mode. |
| `key` | string | Token key to resolve (required when `action` is `"resolve"`; exact filter when `"list"`). |
| `tier` | string | Optional filter for `"list"`: `"primitive"`, `"semantic"` or `"mode_override"`. |
| `prefix` | string | Optional key prefix filter for `"list"` (e.g. `"surface."`, `"radius."`, `"type."`). |
| `reload` | boolean | When `true`, poll watched `.tokens.ron` files on disk before reading. |

Returns:

- For `"list"`: `{ action, theme, mode, default_mode, modes, themes, revision, count, tokens: [{ key, tier, kind, raw, alias_chain, value }] }`.
- For `"resolve"`: `{ action, theme, mode, key, tier, kind, raw, alias_chain, value, revision }`.

### `editor.theme_contrast_report`

| Param | Type | Meaning |
|---|---|---|
| `theme` | string | Loaded theme name, or `"all"` to evaluate every loaded theme (default: active theme). |
| `mode` | string | Single mode name to check; omit to check every mode of the theme. |
| `level` | string | WCAG level: `"aa"` (default: `4.5:1` normal text, `3:1` large text and icons) or `"aaa"` (`7:1` normal text, `4.5:1` large text, `3:1` icons). |
| `only_failing` | boolean | When `true`, `rows` includes only failing pairs. |
| `reload` | boolean | When `true`, poll watched `.tokens.ron` files on disk before measuring. |

Returns `{ level, passed, themes, modes_checked, total, passing, failing, rows: [{ theme, mode, label, foreground, background, foreground_hex, background_hex, role, ratio, required, passed, error }], failures }`.

## Contrast gate CLI

Run the contrast gate across every workspace `.tokens.ron` file and the built-in game-UI theme set:

```console
$ cargo xtask contrast-gate
$ cargo xtask contrast-gate --level aaa --path crates/regia_editor/assets/themes/regia-brand.tokens.ron
```

Any normal-text pair below `4.5:1`, large-text or icon pair below `3.0:1`, missing token, dangling
alias or reference cycle fails the command with a non-zero exit status.

## Error codes

Errors carry `error.data.code`:

| Code | When |
|---|---|
| `theme_bad_action` | `action` is not `"list"` or `"resolve"`. |
| `theme_bad_tier` | `tier` is not `"primitive"`, `"semantic"` or `"mode_override"`. |
| `theme_bad_level` | `level` is not `"aa"` or `"aaa"`. |
| `theme_bad_param` | Another parameter has the wrong JSON type. |
| `theme_unknown` | `theme` names no loaded design token theme. |
| `theme_unknown_mode` | `mode` is not declared by the chosen theme. |
| `theme_key_required` | `editor.theme_tokens` was called with `action: "resolve"` and no `key`. |
| `theme_unknown_token` | `key` does not exist in the resolved mode. |
| `theme_resolve_failed` | A token file failed to parse or contains an unknown alias, cycle or type error. |

<!-- example-calls (ADR-12468) -->
## Example calls

Run from the command line against a live editor session (`regia agent call <method> '<params json>'`). The values are illustrative: the method rows above describe each parameter.

```sh
$ regia agent call editor.theme_tokens '{"action":"resolve","theme":"regia-brand","mode":"dark","key":"surface.panel"}'
$ regia agent call editor.theme_contrast_report '{"theme":"all","level":"aa"}'
```
