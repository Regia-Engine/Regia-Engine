# `Regia.toml` `[profiles.<name>]` table

Named build profiles used by `regia package --profile <name>` and `regia cook --profile <name>`
(`docs/specs/21-tooling-and-packaging.md` § 4, ADR-10537, ADR-15746). Rust:
`regia_cli::manifest::BuildProfile` (stored in `Manifest::profiles`).

```toml
[profiles.low]
base = "shipping"
entry_levels = ["levels/main.level.ron"]
include = ["textures/*.png"]
exclude = ["levels/debug*"]
features = []
no_default_features = false
allow_agent = false
texture_tier = "LOW=1024"
encrypt_content = false
```

| Key | Default | Meaning |
|---|---|---|
| `base` | `"shipping"` | Cargo profile (`"shipping"` or `"dev"`). |
| `entry_levels` | required (non-empty) | Level paths under `assets/` forming the closure roots. |
| `include` | `[]` | Extra asset globs shipped beyond the entry-level closure. |
| `exclude` | `[]` | Asset globs excluded from the closure walk. |
| `features` | `[]` | Extra Cargo features passed to the game package (dev/editor features refused). |
| `no_default_features` | `false` | Passes `--no-default-features` to the game package. |
| `allow_agent` | `false` | Permits the `agent` feature in a shipping playtest profile. |
| `target` | none (`"client"`) | Optional `"client"` or `"server"` (dedicated-server profile). Omitted on serialization when `None`. |
| `lightmap_tier` | none | Optional `[lightmaps.tiers]` entry name. Omitted on serialization when `None`. |
| `texture_tier` | none | Optional `NAME=MAX_EDGE_PX` (`0` = full chain), validated by `TextureTier::from_str` (`texture_tier_invalid`). Omitted on serialization when `None`. |
| `encrypt_content` | `false` | Seals staged paks with the project content key (client profiles only). |

## Manifest compatibility and serialization

`Regia.toml` is the project manifest, not a § 4a frozen content format (`docs/formats/format-hashes.ron`
does not hash it, matching `[runtime]` and `[game]` in `regia-toml-runtime.md` and `regia-toml-game.md`).
Manifests written before `texture_tier` existed load with `texture_tier = None` and write byte-identical
ordinary paks. `BuildProfile` derives both `Serialize` and `Deserialize` (`#[serde(default)]`, with
`#[serde(skip_serializing_if = "Option::is_none")]` on `target`, `lightmap_tier`, and `texture_tier`).

`Manifest::save_profile` validates the profile name, `texture_tier`, and the full updated manifest before
atomically replacing `Regia.toml` (temp file + rename), so invalid values fail with `texture_tier_invalid`
and leave `Regia.toml` unchanged. `regia upgrade-project` preserves `[profiles.<name>]` tables and
`texture_tier` verbatim when stamping `[project] engine`.

## CLI override precedence

- **`regia cook --profile <name>`**: feeds `[profiles.<name>] texture_tier` to
  `regia_asset_pipeline::texture_tiers::write_texture_tier_paks_with` when no `--texture-tier` flags are
  given on the CLI. Passing one or more `--texture-tier` flags overrides the profile's `texture_tier`.
- **`regia package --profile <name>`**: uses `[profiles.<name>] texture_tier` unless `--texture-tier
  NAME=MAX_EDGE_PX` is passed on the CLI, which overrides the profile's tier (and also applies to built-in
  client profiles `dev` and `shipping`).
- **Server profiles** (`target = "server"` or built-in `server`): ignore `[profiles.<name>] texture_tier`
  and refuse an explicit CLI `--texture-tier` with `texture_tier_invalid` before cooking or clearing staged
  output.
