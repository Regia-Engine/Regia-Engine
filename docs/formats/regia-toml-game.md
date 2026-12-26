# `Regia.toml` `[game]` table

Game settings the running game reads at start-up. Today: the pause key and its screen (ADR-10104,
`docs/specs/14` Part B). Rust: `regia_framework::game_pause::GamePauseConfig`, read once by
`GamePausePlugin` (part of `regia::DefaultPlugins`) from the project root (`$REGIA_PROJECT` or the nearest
`Regia.toml`).

```toml
[game]
pause = false
pause_key = "Pause"
pause_gamepad = "none"
pause_screen = "default"
```

| Key | Default | Meaning |
|---|---|---|
| `pause` | `false` | `true` turns the pause on: the `TogglePause` action in the `Pause` input context pauses and resumes the game. |
| `pause_key` | `"Pause"` | The physical key name of the default `TogglePause` binding (`Pause` is Pause/Break). `"none"` (or empty) binds no key. |
| `pause_gamepad` | none | A gamepad button for `TogglePause`: `South`, `East`, `West`, `North`, `LeftShoulder`, `RightShoulder`, `LeftTrigger`, `RightTrigger`, `LeftStick`, `RightStick`, `DPadUp`, `DPadDown`, `DPadLeft`, `DPadRight`, `Start`, `Select`, `Mode`. `"none"` (the default) binds none. Another name is an error. |
| `pause_screen` | `"default"` | `"default"` (the built-in Paused screen), `"none"` (nothing; the game draws its own), or a `.ui.ron` path under `assets/` (`ui/pause.ui.ron`, `assets://ui/pause.ui.ron` or the template name `pause`). |

The table and every key are optional, so manifests without them read as before: no version bump, and the table is
not a frozen format (`Regia.toml` is the project manifest, not a § 4a content format; the `[runtime]` table set the
same rule, ADR-7070). Keys other than these four (beside the `[game.pause_policy]` table below)
are ignored, so later game settings can join the table. A key of
the wrong type, or an unknown `pause_gamepad` name, logs `game_settings_invalid` and the pause stays off. When the
project's input config binds `TogglePause` itself, that binding is used and `pause_key` / `pause_gamepad` add
nothing. The agent's `game.pause_state` reports the live values.

A packaged game has no loose `Regia.toml`: `regia package` copies the table as the `game` object of `build_info.json`
(beside the executable; the APK assets root on Android), and `GamePausePlugin` reads it from there when no manifest
is found, the way `[boot]` travels (ADR-7893).

## The `[game.pause_policy]` table

The multiplayer pause policy of a networked session (spec 124 § 5.5, ADR-10374): a base patch over
the engine's networked default, with per-mode patches over the base. The session resolves the
policy in force once, at match start, from the first source that has one: code, the rule set's
`.rules.ron` v2 `pause:` patch (applied over this table), this table, the engine default
(`regia_rules::pause::resolve_policy`). Additive keys, the same no-version rule as the rest of the
table.

```toml
[game.pause_policy]
enabled = true
rights = ["Host", { Role = "commander" }]           # who pauses directly
without_right = { Request = { to = "holders", expires_after_s = 15.0, charge = "approver" } }
budget = { max_pauses = 3, max_total_s = 600.0 }    # either limit first; absent fields do not limit
countdown = { resume_s = 3.0, timeout_s = 10.0, interruptible = true }
orphan_resume_after_s = 60.0

[game.pause_policy.modes.deathmatch]                # a per-mode patch over the base
enabled = false
```

Every field of the policy (`regia_rules::pause::PausePolicy`, spec 124 § 5) is optional and keeps
the default: `enabled`, `rights`, `without_right` (`Refuse`, `Request` with `to`/`expires_after_s`/
`charge`, or `Vote` with `needed`/`window_s`), `budget` (`max_pauses`, `max_total_s`, `exempt`,
`fresh_for_new_occupant`), `resume` (`pauser`, `host`, `admins`, `holders`, `anyone_after_s`,
`without_right`), `countdown` (`resume_s`, `timeout_s`, `interruptible`), `auto_resume_after_s`,
`orphan_resume_after_s`, `on_pauser_leave` (`Keep` or `Resume`), `abuse`, `while_paused`, `on_load`.
A nested section replaces the whole section. Unknown keys are an error naming the table
(`pause_policy_from_manifest`), and a local session reads only `countdown.resume_s`
(`PausePolicy::local_default`). A wrong policy table never breaks the pause key itself: the policy
is read apart from the `[game]` keys above.

The `pause_policy` keys ride to a packaged game in the same `build_info.json` `game` object
(`regia package` copies the `[game]` table whole), read back with `pause_policy_from_package`.

## Assistant seat and gameplay defaults

Batch 4 adds `[agent] seat = "drive" | "assist" | "off"` and `[project] gameplay = "visual" | "rust"`.
Missing seat means assist; older projects retain Rust gameplay. These optional keys do not change the
content version. `regia upgrade-project --write` inserts `seat = "assist"` and `gameplay = "rust"`
where absent, preserves explicit choices, and creates the ordinary upgrade backup before writing.
The upgrade is idempotent. Project Settings ▸ Agent and `regia project seat` persist the seat.
An invalid seat is refused; runtime loading fails closed to off. See
[Agent seat](../../book/agents/agent-seat.md) for the cooperative control contract.
