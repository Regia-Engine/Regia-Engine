# `.regiabundle` container (version 1)

ADR-16560; `regia_handoff::REGIABUNDLE_VERSION`. One file that carries a player-owned bundle through a share sheet or
a file manager: a header, a `regia-bundle/1` manifest and the payload. Design and platform rules:
[`docs/specs/146-companion-handoff.md`](../specs/146-companion-handoff.md) § 9.

| Offset | Size | Field | Rule |
|---|---|---|---|
| `0` | 8 | magic | ASCII `RGBNDL`, then two zero bytes |
| `8` | 4 | version | little-endian `u32`, `1` |
| `12` | 4 | manifest length | little-endian `u32`, `1..=65536` |
| `16` | manifest length | manifest | UTF-8 JSON, below |
| after the manifest | `size` | payload | the plaintext bytes; the file ends with the last one |

The manifest is one JSON object. Every key is required and an unknown key is refused:

| Key | Type | Meaning |
|---|---|---|
| `schema` | string | `regia-bundle/1` |
| `game_id` | string | stable id of the game that owns the bundle |
| `game_display_name` | string | name shown during a transfer |
| `packages` | object of strings | `android`, `ios`, `windows`, `linux`, `macos`; an empty string means no package there |
| `name` | string | file name in the receiver's inbox, one path segment |
| `size` | integer | payload bytes |
| `sha256` | string | hex SHA-256 of the payload |
| `chunk_size` | integer | bytes per chunk of a LAN transfer, `1..=4194304` |
| `kind`, `kind_version` | string, integer | game-defined tag and revision |
| `rules_id` | string | id of the rules the bundle was built with |
| `min_game_version` | string | oldest game version that can unpack it |

`write_regiabundle` writes the file, `inspect_regiabundle` reads the header and manifest, and `import_regiabundle`
also checks the game id, the length and the SHA-256 before the payload appears in the inbox.

**Versioning** (`docs/specs/12-assets.md` § 4a): version 1 is the first version, so there is no migrator
(`regiabundle_migration_sources()` is empty) and the reader refuses any other version before it reads the manifest.
`cargo xtask check-formats` hashes the header layout and the manifest keys (entry `regiabundle`). It is a transfer
file, never project content, so `regia upgrade-project` does not touch it. The frozen corpus file is
`crates/regia_agent/tests/fixtures/format-corpus/regiabundle/v1.bin`; `regia_handoff`'s tests load it, write it again
byte for byte, and run truncated and changed copies through the reader.
