# `.matchsave` (match save, version 1)

A multiplayer match save (spec 123 § 4, ADR-10372, pause section from ADR-10154). One file is the
world at one tick, the seat table, the rules state when the game uses it, optional game sections,
and an optional pause blob. `regia match info`, `regia match verify` and `regia match upgrade`
read it. `regia upgrade-project` does not: a save is user data, migrated on read.

Binary, little endian. The header and the `seats` body are postcard. Other section bodies are
opaque to the container.

```text
magic        4   b"RMSV"
version      u16 1
flags        u16 bit 0 autosave, bit 1 successor, bit 2 local
header_len   u32
header       postcard MatchSaveHeader
count        u16
section * count:
  kind       u16
  name       u8 length, then UTF-8 (at most 64 bytes)
  version    u32
  length     u64
  hash       BLAKE3 of the body
  body       `length` bytes
trailer      BLAKE3 of every byte before it
```

Section kinds:

| Kind | Name | Required | Body |
|---|---|---|---|
| 1 | `world` | yes | game world bytes, at most 256 MiB |
| 2 | `seats` | yes | postcard `Vec<SeatRecord>`, seats strictly increasing |
| 3 | `rules` | when the game uses the rules crate | postcard of the `MatchSession` serde value tree, section version 1 |
| 4 | `game:<name>` | no | game-owned bytes; at most 62 of these |
| 5 | `thumbnail` | no | at most 256 KiB |
| 6 | `pending` | no | at most 16 MiB |
| 7 | `pause` | no | opaque, section version 1, read back verbatim |

The header carries the game id and version, the sim tag and version, the content check, the
engine version, the save kind, the chain link, the tick and tick rate, the state check, an
optional `PauseRecord`, the seat policy and the player-facing metadata. `PauseRecord` is
`{ kind, by_seat, by_name (<= 24 bytes), at_world_tick, paused_ticks }`. `kind` is a `u8`:
0 direct, 1 granted, 2 voted, 3 admin, 4 loaded, 5 engine.

## Example

The corpus file `v1.matchsave` is a paused server-world save: game `g`, sim tag `SIMTEST`,
sim version 1, one vacant seat, and four sections (`world`, `seats`, `rules`, `pause`). The
pause record is direct, by seat 1, name `Ada`. The file starts:

```text
52 4d 53 56   magic RMSV
01 00         container version 1
00 00         flags
```

Rewriting that file with `MatchSaveWriter` produces the same bytes.

## Caps

A value over a cap is `match_save_too_large` and names the field.

| Field | Limit |
|---|---|
| `file` | 512 MiB |
| `world` | 256 MiB |
| any other section | 16 MiB |
| `thumbnail` | 256 KiB |
| `sections` | 64 |
| `game` | 62 sections |
| `seats` | 256 |
| `stints` | 1024 per seat |
| section `name`, `label` | 64 bytes |
| pause `by_name` | 24 bytes |

## Error codes

| Code | When |
|---|---|
| `match_save_corrupt` | Bad magic, a bad section hash, a bad trailer, or a malformed header. The message names the section or field. |
| `match_save_newer_format` | Container version newer than this build. The message names both versions. |
| `match_save_too_large` | A cap above. The message names the field. |
| `match_save_io` | The path is empty or the file could not be read or written. |
| `match_save_other_game` | `game_id` is not the running game. |
| `match_save_other_sim` | `sim_tag` is not the running sim. |
| `match_save_sim_version` | The sim version is newer, or older and a migration step is missing. Names both versions, the writing game version, and the first missing step. |
| `match_save_content_mismatch` | Content differs while the sim version matches, and the game did not allow the change. Names the field. |
| `match_save_state_mismatch` | The loaded world failed the state check. |
| `match_save_kind` | The save kind is not the kind the caller is loading into. |

`match.save_info` and `match.verify` answer the container codes (`match_save_corrupt`,
`match_save_io`, `match_save_newer_format`, `match_save_too_large`). They do not load a world.
See `book/agents/match-saves.md`.
