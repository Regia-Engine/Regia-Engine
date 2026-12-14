# Physical play backend

```sh
regia play-gate physical ./package/player ./tests/menu.track.ron --out ./proof
regia play-gate physical ./package/player ./tests/move.track.ron --out ./walk-proof --walkto 25 40 --radians-per-pixel=-0.002
```

Linux only. Install `sway`, `wlrctl` and `grim` on the proof host, with the standard XKB
include database used by sway. The runner starts an
owned headless sway with a private runtime socket, fresh home, pixman rendering, 1280x720 output
and XWayland disabled. It starts the executable directly with its parent as working directory;
repeat `--player-arg VALUE` for literal arguments. The packaged executable needs no agent feature,
agent token, injected input API or debug socket. The backend validates all required tools before
creating its new output directory. An existing `--out` is refused.

Tracks keep the existing v1 `.track.ron` format. Durations are real milliseconds here. Named key
edges use a persistent Rust Wayland virtual keyboard with a standard US evdev XKB map, never text
typing. `key:KeyW` becomes `w`; names such as
`Escape`, `Return`, `Left` work. Action names require explicit physical-key tracks. Each edge keeps the fixed evdev code and waits
for a compositor roundtrip. Named letters/digits,
common modifiers/navigation and F1..F12 are supported; `evdev_N` selects other codes 1..255.
Destroying the virtual keyboard releases its held keys.
Relative pointer steps call `wlrctl pointer move`; wheel steps call `wlrctl pointer scroll` with
15 pixels per notch (positive track notch scrolls up). These are real Wayland pointer events.
`Tap`/`TapN` targets `mouse:Left`, `mouse:Middle`, `mouse:Right` emit real clicks. Held mouse buttons/dragging are not supported.
A `Mouse` step moves immediately
and then waits its duration. Sections and the final state capture PNGs via grim. Required expects
consume fresh, complete log lines in order; an optional miss continues. Held keys are released on
success/failure, and owned child processes stop on normal error/exit or SIGINT/SIGTERM.

`--until REGEX --until-key w` holds a named key until a fresh complete player-log line matches.
`--walkto X Z` uses the latest complete JSONL pose record emitted to stdout/stderr by the game:

```json
{"play_pose":{"x":0,"z":0,"yaw":0}}
```

Yaw follows Regia's right-handed coordinates: radians, zero toward -Z, positive toward -X. Match `--radians-per-pixel` to the game's
signed mouse sensitivity (default -0.002 radians/pixel). The controller turns with relative pointer motion, then pulses `w`
when within 0.08 radians. It never advances twice from the same pose record. Arrival requires a
fresh observation within `--tolerance-m` (default 1 meter). No pose instrumentation is needed for
ordinary track/expects; walking requires those optional gameplay telemetry records, not an agent.

Budgets: `--pulse-millis` defaults to 100; `--feedback-steps` defaults to 1000 (maximum 10000) for
each feedback phase. `--max-millis` defaults to 300000, at most 3600000 for the entire session.
Logs are bounded to 16 MiB. Output: `player.log`, `compositor.log`, `frame-NNNN.png`, fresh home and
`play_gate_physical.json` with success/failure. Launch errors before session creation return errors
without a report. Runtime budgets use deadlines; tests use deterministic fake transport steps.

Agent orchestration: `play.physical_plan {executable,track,out,max_millis?,until?,walkto?}` validates
project confinement and returns literal `argv`, required tools and `target_agent_required:false`.
It requires `play` permission and is rate-limited as mutating because it takes an output path
(ADR-14582). Planning itself creates no files and never launches a process. Read-only clients
cannot call it. Execute the returned argv on the proof host. The
planning method can run on any platform; actual OS input is Linux only. Paths follow standard
`path_outside_project` rules; invalid requests return `F0002`, missing files `F0003`.
CLI errors use message codes `physical_params`, `physical_key`, `physical_budget`, `physical_log`,
`physical_expect`, `physical_until`, `physical_walkto`, `physical_tools`, `physical_output`,
`physical_compositor`, `physical_player`, `physical_input`, `physical_cancelled`, `physical_platform`.

Checks: `cargo test -p regia_cli --test play_physical` covers real-event dispatch intent, held-key
cleanup, distinct complete expect lines, stale pose refusal and deterministic steering. These are
controller tests; a compositor run with an agent-disabled packaged player is separately required.
No compositor run or screenshot golden is implied by the controller tests.

`cargo test -p regia_platform --lib virtual_keyboard` checks the native keyboard wire protocol,
a real SCM_RIGHTS keymap FD, fixed W/Shift codes, modifier transitions and malformed headers.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
play.physical_plan {"executable": "<executable>", "out": "<out>", "track": "<track>"}
```
