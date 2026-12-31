# `config/validation.ron` (asset validation rules, v2)

Spec: `docs/specs/32-asset-validation-and-audit.md` §§ 4.4 and 14. Proposed in ADR-1668 (v1) and ADR-16449 (v2);
read by `regia assets validate`, the `cook` gate, `editor.asset_validate { rules }`, the post-write agent check,
and the Play hold. Frozen from its first release: version 2 adds the optional `write_check` section and the optional
`mesh_bone_budget` limit (ADR-16651); version 1 files load unchanged with the defaults of both and upgrade via `regia
upgrade-project` (`docs/specs/12-assets.md` § 4a). Registered in `cargo xtask check-formats` (`validation`, the `Rule`
variants with their fields and `write_check`) since ADR-2316.

```ron
(
    format_version: 2,                // 1 or 2; 0 or a newer version is refused
    validate_on_save: true,           // default true
    cook: Warn,                       // Off | Warn | Fail; default Warn
    exclude: ["assets/dev/**"],       // path globs left out of gathered scopes
    roots: ["assets/levels/**"],      // reachability roots for the orphan check (default: scene assets)
    limits: (                         // the built-in limits; every key optional
        max_texture_dimension: 4096,
        texture_power_of_two: false,
        mesh_triangle_budget: 200000,
        max_path_len: 200,
        mesh_bone_budget: 256,        // most bones of one skin or skeleton; read by the kit check
    ),
    rules: [
        PathStyle(id: "lowercase", glob: "assets/**", style: SnakeCase, severity: Error),
        SizeBudget(id: "texture-cap", kind: Texture, max_bytes: 16777216, severity: Warning),
        SizeBudget(id: "level-closure", glob: "assets/levels/*", max_closure_bytes: 1073741824,
                   max_closure_assets: 5000, severity: Error),
        Forbid(id: "ui-not-dev", from: "assets/ui/**", to: "assets/dev/**", severity: Error),
        MaxDependencies(id: "prefab-fanout", glob: "assets/prefabs/**", max: 64, severity: Warning),
        NoCycles(id: "no-cycles", glob: "assets/**"),
    ],
    write_check: (                    // optional (v2, spec 32 § 14)
        mode: Report,                 // Off | Report | Block; default Report
        block_play_on: Error,         // Error | Warning; default Error
    ),
)
```

- Every top-level key is optional. Unknown fields or variants are errors (`deny_unknown_fields`), reported as
  `invalid_config` with the line and column; rule ids must be unique and non-empty.
- Optional rule fields are written without `Some(..)`: `style: SnakeCase`, `max_bytes: 100`.
- `severity` is `Info`, `Warning` or `Error` (default `Error`). A `Warning` does not fail an asset unless the run
  sets `warnings_fail` (or the CLI runs `--strict`).
- Rules: `PathStyle { id, glob, style?, target?, prefix?, suffix?, allowed_chars?, max_len?, severity }` (`style`:
  `SnakeCase`, `KebabCase`, `LowerAscii`; `target`: `Stem` (default) or `Path`); `SizeBudget { id, glob?, kind?,
  max_bytes?, max_closure_bytes?, max_closure_assets?, severity }` (at least one limit); `Forbid { id, from, to,
  severity }`; `MaxDependencies { id, glob, max, severity }`; `NoCycles { id, glob, severity }`.
- Globs: `*` any run except `/`, `**` any run including `/`, `?` one character except `/`.

## Version 2 (`write_check`, ADR-16449)

Version 2 adds the optional `write_check` table (`deny_unknown_fields`):

- `mode`: `Off` (no automatic check on agent writes; `scene.check` still runs), `Report` (default; attach `check` to
  the write result and publish findings to the Problems panel), or `Block` (as `Report`, and hold `editor.play` /
  toolbar Play while any finding at or above `block_play_on` is open for the open level).
- `block_play_on`: `Error` (default) or `Warning`.
- **Migration (v1 → v2).** A v1 file reads unchanged with `write_check: (mode: Report, block_play_on: Error)` and
  upgrades in memory to version 2. `regia upgrade-project` rewrites `format_version: 1` to `format_version: 2` while
  keeping comments and layout intact.
