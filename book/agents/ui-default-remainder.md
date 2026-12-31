# Checkbox, focus mode, icon markup and theme schema

ADR-14073. Code: `regia_ui::widgets::Checkbox`, `regia_ui::focus::FocusMode`,
`regia_ui::resolve_markup_icons`, `regia_ui::check_theme_schema`.

No agent method. A toggle has none either; these types are components and a schema check, driven by a
click, a key, or a direct call.

## Checkbox

`Checkbox { checked, indeterminate }` on an entity. A `Click` on that entity toggles `checked` and emits
`ValueChanged(Bool)`. An indeterminate box becomes checked and clears `indeterminate`. `Selected` matches
`checked` after the widget pass, so the theme selected layer is the checked look. The accessibility role
is `CheckBox` and `checked` is the box's `checked` field.

## Focus mode

`FocusMode` is opt-in.

| Variant | Navigation | Click |
|---|---|---|
| absent | can land here | text fields focus; other widgets do not |
| `All` | can land here | focuses this node |
| `Click` | skipped | focuses this node |
| `None` | skipped | does not focus (a text field's press still moves the caret) |

Tab from a `Click` node, which is not a navigation candidate, starts again at the first navigable node.
A new input layer's default focus also skips `Click` and `None`.

## Icon markup

`parse_markup` turns `<icon=name>` into a span whose font family is `icon-<name>`. `resolve_markup_icons`
returns the atlas drawing for each such span whose name is loaded. An unknown name, or `<icon=>`, is left
out. The spans are not rewritten.

## Theme schema

`check_theme_schema(source, path)` accepts the built-in themes and rejects an unknown structural key on
the document, a font, a type, a variation or a style rule. Token maps and property maps stay open.
`parse_theme_ron` still ignores unknown top-level fields. The key list is `docs/formats/theme.schema.json`.
It also lists the types the built-in themes hold, such as `Checkbox`, `Radio`, `SpinBox`, `Tabs.indicator` and
`Toast.bar` (ADR-16834). A type of your own is still accepted: the list is for editors that complete names.

## Errors

| Code | Meaning |
|---|---|
| `theme_unknown_key` | `check_theme_schema` found a structural key that is not in the schema. The key is in the message. |
| `theme_parse` | The schema checker could not parse the file, and the failure was not an unknown structural key. |

`ThemeError::code` also returns `theme_unsupported_version`, `theme_value`, `theme_unknown_reference`,
`theme_cycle`, `theme_unknown`, `theme_unknown_parent`, `theme_extends_cycle` and `theme_variation` for the
loader errors of the same names.

## Failure example

```text
theme file probe.theme.ron: unknown key `not_a_theme_key`
```

Code: `theme_unknown_key`.
