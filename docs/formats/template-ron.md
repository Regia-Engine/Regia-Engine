# template.ron: template descriptor (v1)

`docs/specs/143` § 3.3 and § 3.4, ADR-15290. Code: `regia_templates` (`TemplateDescriptor`,
`parse_template_descriptor`, `write_template_descriptor`, `descriptors`, `resolve_template_id`). Registry name
`template-descriptor`. Version 1 is new: there is no migrator. The `format_version` is read before the typed
parse: above 1 is refused as newer, 0 as unsupported. Unknown fields are refused. A file is at most 64 KiB.

Every template folder, `crates/regia_templates/templates/<id>/`, holds one `template.ron`. The crate compiles the
files in, so `regia new --list-templates`, the editor's project browser, `regia setup`'s template question and
`cargo xtask templates-check` read the same list. The file is not copied into a new project.

## Schema

```
TemplateDescriptor(
    format_version: u32,                  // 1
    id: String,                           // snake_case, the folder name, what `regia new --template` takes
    aliases: [String] = [],               // other spellings (`first-person`, `empty`): lowercase letters,
                                          // digits, `_` and `-`; never an id, never shared by two templates
    title: String,                        // the gallery card title, not empty
    summary: String,                      // one line: the `--list-templates` description
    kind: Blank | Game | Minimal | Networked,
    dimension: "2d" | "3d",               // a quoted string
    gameplay: [Visual | Rust],            // at least one, no repeats; the first is the default
    gallery: bool,                        // true: the gallery's main row; false: under "More"
    thumbnail: String,                    // relative `.png` path inside the template folder (512x288)
    platforms: [String],                  // at least one of linux, windows, macos, android, ios, deck, web
    features: [String] = [],              // filter tags (`3d`, `character`, `net`)
    starter_default: None | Pack(String), // the starter pack class a new project gets by default
    constraints: [TemplateConstraint] = [],
    smoke: Option<String> = None,         // the smoke test, relative to the project root; None: the default
                                          // few-frame run of the template's executable
    min_engine: String,                   // `major.minor.patch`
)
TemplateConstraint(
    option: String,                       // a creation option: `starter`, `platforms`, `gameplay`
    rule: Force(String) | Hidden,         // always this value, or not offered
)
```

Paths use `/`, are relative and have no `..` component.

## Example

```ron
TemplateDescriptor(
    format_version: 1,
    id: "first_person",
    aliases: ["first-person"],
    title: "First Person",
    summary: "A first-person starter: WASD and mouse-look, a crosshair, a gate with a button, a pause menu and quicksave.",
    kind: Game,
    dimension: "3d",
    gameplay: [Rust],
    gallery: true,
    thumbnail: "assets/thumbnail.png",
    platforms: ["linux", "windows", "macos", "android", "ios", "deck"],
    features: ["3d", "character", "save"],
    starter_default: Pack("core"),
    constraints: [],
    smoke: Some("game/tests/agent_smoke.rs"),
    min_engine: "0.9.4",
)
```

## Checks

- `cargo test -p regia_templates --lib template_descriptors_parse`: every compiled descriptor parses, its id
  matches its folder, aliases are unique and resolve to their template.
- `cargo xtask templates-check`: every descriptor parses; the smoke file exists; the thumbnail exists (a
  missing thumbnail is an error for a `gallery: true` template and a warning otherwise); each listed gameplay
  variant creates, builds and smokes.
- `cargo xtask check-formats`: the serde shape is pinned in `docs/formats/format-hashes.ron`; the corpus fixture
  is `crates/regia_agent/tests/fixtures/format-corpus/template-descriptor/v1.ron`, checked by
  `crates/regia_cli/tests/template_descriptor_corpus.rs`.
- The parser's fuzz-style test is `template_ron_never_panics` in `crates/regia_templates/src/descriptor.rs`.
