# Match saves

`match.save_info` and `match.verify` read one `.matchsave` file (spec 123, ADR-10372). Later changes
extend this page with load, claim and chain calls. These two do not load a world.

The container is `docs/formats/match-save.md`: magic `RMSV`, version 1, a postcard header, named
sections each with a BLAKE3, and a trailer BLAKE3. Section kind 7 `pause` is optional and opaque.

## `match.save_info`

`match.save_info` takes `path`, the file. Every `match.*` path is relative to the project, or absolute
under the project, the temp directory, an `output_roots` entry or the game's `saves/match` folder; any
other place is `path_outside_project` ([Request paths](safety.md#request-paths)). It answers the header and the
seat table:

`game_id`, `game_version`, `sim_tag`, `sim_version`, `engine_version`, `tick`, `tick_hz`,
`label`, `kind` (`server-world` or `lockstep`), `save_id`, `paused` (or null), `sections`
(`name`, `version`, `length`) and `seats` (`seat`, `team`, `occupant`, `name`, `roles`).

## `match.verify`

`match.verify` takes `path`. It checks the container (magic, version, section hashes, trailer,
caps). It answers `ok`, `container` (`ok`), `save_id`, `world_load` and `version_policy`.

The world load needs a game hook. Until a game registers one, both lines are the text
`not checked: no game hook`.

## CLI

`regia match info <file>` prints the header and the seat table. `regia match verify <file>`
prints the container verdict and `not checked: no game hook`. `regia match upgrade <file>`
rewrites that one file in place. `regia upgrade-project` does not rewrite saves.

## Error codes

| Code | When |
|---|---|
| `match_save_corrupt` | The bytes are damaged. The message names the section or field. |
| `match_save_io` | `path` is empty, or the file could not be read or is not a regular file. |
| `match_save_newer_format` | The container version is newer than this build. The message names both versions. |
| `match_save_too_large` | A cap in `docs/formats/match-save.md` was exceeded. The message names the field. |

`F0002` when `path` is missing or not a string. A missing file is `match_save_io`, not a new code.

The library also refuses `match_save_other_game`, `match_save_other_sim`, `match_save_sim_version`,
`match_save_content_mismatch`, `match_save_state_mismatch` and `match_save_kind` when a game loads
the save. These two methods do not run that check.

## Lockstep save and load

`match.save` writes one lockstep `.matchsave` (spec 123 § 6, ADR-10403). It does not open a socket
and it does not read a running host: the caller passes the stepped tick. Work item M2
(`v08-msave-server-world`) folds its own arms into the same module when it lands.

| Param | Meaning |
|---|---|
| `path` | The file, under the roots `match.save_info` names. |
| `tick` | The stepped tick the save was taken at. Required. |
| `delay` | The input delay recorded in the header. The next session's countdown uses its own config. |
| `world_hash` | The world hash at `tick`. Zero when omitted. |
| `world_hex` | The world bytes, hexadecimal. Empty when omitted. |
| `corroborated` | Whether a checkpoint agreed `world_hash`. A save taken off a checkpoint is false. |
| `seats` | Optional seat rows: `seat`, `occupant` (`human`, `ai` or `vacant`), `name`, `profile`, `identity_hex` (32 hex characters). |
| `pending` | Optional frames built past `tick`: `tick` and `body_hex`. They are stored and not replayed. |
| `label` | The save label. |
| `game_id` | The game id. `regia.lockstep` when omitted. |

It answers `save_id`, `tick`, `path`, `kind` (`lockstep`), `bytes`, `delay` and `corroborated`.

`match.load` takes `path`. It reads a lockstep file and answers `tick`, `kind` (`lockstep`),
`delay`, `state_check`, `pending_dropped` (always true: pending frames are dropped), `corroborated`
and `save_id`. It does not open a socket and it does not start a match. A server-world file is
`match_save_kind`.

`net.lockstep` reports the start vote on a host that opened from a save: `start_votes`,
`start_tick` and `start_vote_state` (`pending`, `agreed`, `mismatch`, `timeout`, or empty).

A dedicated server whose observer does not load state cannot take this save. That refusal is
`lockstep_observer_cannot_save`. A listen host's own seat can. The start stays `pending` until
every expected human voter has sent both the world hash and the record tag. A seat in the
minority on either is reloaded. One vote against one holds the start and reloads nobody. A host
in the minority ends the start with `match_save_state_mismatch`.

The start vote has a deadline (ADR-10613): the larger of the lockstep config's
`timeout.start_grace_ms` and `timeout.timeout_ms`, from the start (a reloaded seat gets a full
window from its reload). A start that has not agreed by then is refused with
`match_save_start_vote_timeout` and `start_vote_state` `timeout`: a voter never sent both halves,
or the votes stayed tied. The host event `StartTimeout` lists the seats that had not sent both
halves (none for a tie). A vote that arrives after the refusal does not reopen the start.

| Code | When |
|---|---|
| `match_save_not_started` | `match.save` was called without `tick`. |
| `match_save_kind` | `match.load` was given a save that is not lockstep. |
| `match_save_corrupt` | The bytes are damaged, or the container refused the write. |
| `match_save_io` | `path` is empty, or the file could not be read or written. |
| `match_save_newer_format` | The container version is newer than this build. |
| `match_save_too_large` | A cap in `docs/formats/match-save.md` was exceeded. |
| `lockstep_observer_cannot_save` | The observer does not load state, so it cannot write a lockstep save. |
| `match_save_state_mismatch` | The host's start vote lost to a strict majority on the world hash or the record tag. The host ends the start. |
| `match_save_start_vote_timeout` | The start vote did not agree before its deadline: a voter never sent both halves, or the votes stayed tied. The host ends the start. |

`F0002` when `path` is missing, a hex field is not hex, or a number is out of range.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
match.load {"path": "checkpoint.matchsave"}
match.save {
             "corroborated": false,
             "delay": 2,
             "game_id": "g",
             "label": "checkpoint",
             "path": "checkpoint.matchsave",
             "tick": 40,
             "world_hash": 1,
             "world_hex": "0102"
           }
match.save_info {"path": "checkpoint.matchsave"}
match.verify {"path": "checkpoint.matchsave"}
```
