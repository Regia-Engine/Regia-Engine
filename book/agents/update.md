# Self-update (agents)

Two methods read and start a game's self-update check. ADR-14442, ADR-14791 and ADR-14850 hold the design.
`AgentPlugin` installs both methods in every app that has the agent (`regia_agent::install_builtin_extensions`), and
they live on the world's `AgentExtension`. They read the `Updates` resource, which `regia_update::UpdatePlugin`
inserts. In an app without that plugin, both methods answer `plugin: false`.

Neither method downloads or installs anything. Staging and the swap run only when the game itself calls
`regia_update::Install`.

| Method | Permission | Params | Result |
|---|---|---|---|
| `update.status` | read | none | `{ plugin, mode, mode_text, current, launcher, platform, decision, offered, halt_message, error, checking, checks, journal_phase, bad_version }` |
| `update.check` | play | none | `{ plugin, started, checking }` |

## `update.status`

| Field | Meaning |
|---|---|
| `plugin` | `false` without `UpdatePlugin`. When it is `false`, no other field is present. |
| `mode` | `apply` when this install may update itself, `check_only` when it may not. |
| `mode_text` | For `check_only`, the sentence that tells the player how to update instead: through Steam, Flatpak, Snap, the store, or the system's package manager. `null` for `apply`. |
| `current`, `launcher` | The running game's version and the launcher's version. |
| `platform` | The archive key this build looks for in a manifest (`linux-x86_64`, `windows-x86_64`, ...). |
| `decision` | The last finished check's answer, or `null` before one finishes and after a failed one. The values are `up_to_date`, `halted`, `no_build`, `launcher_too_old`, `known_bad` and `install`. |
| `offered` | The version that `install`, `no_build`, `launcher_too_old` or `known_bad` names. |
| `halt_message` | The release owner's message when `decision` is `halted`. |
| `error` | Why the last check failed, as one player-facing line: offline, timed out, or a manifest that did not verify. It starts lower case so a launcher can put the game's name or "Update check failed:" in front. |
| `checking` | A check is running. |
| `checks` | How many checks have started since the app started. |
| `journal_phase` | `swapping` or `probation` while an install is in progress, otherwise `null`. |
| `bad_version` | The version that was rolled back last. The game does not offer that version again. |

## `update.check`

This method starts one check on a thread of its own and returns at once. `started` is `false` (and nothing new
starts) while a check is already running. The `Update` schedule polls the check once per frame without blocking. To
see the answer, call `update.status` until `checking` is `false`, then read `decision` or `error`. In a run started
with `--no-update-check` (or `REGIA_NO_UPDATE_CHECK=1`), no check starts and `started` is `false`
([Start-up report](startup.md)).

```json
{"method": "update.check", "params": {}}
{"result": {"plugin": true, "started": true, "checking": true}}
{"method": "update.status", "params": {}}
{"result": {"plugin": true, "mode": "apply", "decision": "install", "offered": "0.3.0", "checking": false, "...": "..."}}
```

## Errors

Neither method takes a parameter. Both methods give the same answer to any parameter: `F0002`, with `data.reason`
set to `unknown_field` for a named parameter or `invalid_value` for a value that is not an object.

See also [Ship self-updates](../how-to/ship-self-updates.md).
