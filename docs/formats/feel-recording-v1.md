# Feel recording: `.feelrec` v1

ADR-14443. New file family `feel-recording`: per-tick samples of the values that make a game feel the way
it does (speed, acceleration, yaw rate, thrust), captured from one run of one scenario so a second run
can be compared against it. Reader and writer: `regia_feel::Recording` (`Recording::parse`,
`Recording::write`, `Recording::to_text`); a game builds one tick by tick with `regia_feel::Recorder`.
The comparison is `regia_feel::compare` with a [tolerance spec](feel-tolerance-v1.md). Fuzz target
`feel_recording_parse`; corpus `feel-recording/v1.feelrec`. A recording is a run output, not project
content, so `regia upgrade-project` does not plan it.

## v1

UTF-8 text, one record per line, `\n` line ends (a `\r` before the `\n` and a missing final newline are
accepted on read; the writer emits neither). Blank lines are refused. Every error names its 1-based line
(`feel_recording_invalid`).

```text
regia-feel 1
meta game=partner-game
meta scenario=hover-accel
meta build=0.9.0-dev
meta tick_hz=60
meta note=flat ground, no wind
channel speed m/s
channel accel m/s2
channel yaw rad
row 0 0 25 0
row 0.25 5.5 19.5 0.125
```

1. **Header.** The first line is `regia-feel <version>`. Any version other than 1 is refused before
   anything else is read (`feel_recording_version`, the message names the version found).
2. **Meta.** `meta <key>=<value>` lines, split at the first `=`. Keys are 1–64 bytes of `A-Za-z0-9_.-`
   and unique. Values may hold spaces and `=` but no control characters. `game`, `scenario`, `build` and
   `tick_hz` are required and non-empty; `tick_hz` is a positive finite number. Other keys are free and
   kept in order.
3. **Channels.** `channel <name> <unit>` lines, 1 to 256 of them. Names follow the key rule and are
   unique. Units: `s`, `m`, `m/s`, `m/s2`, `rad`, `rad/s`, `N`, `1` (dimensionless).
4. **Rows.** `row <t> <v1> ... <vN>`: the time in seconds then exactly one value per channel, in channel
   order. Every number is a finite `f64` (`nan` and `inf` are refused); `t` is strictly increasing. At
   most 10 000 000 rows. A recording may have no rows.

Meta lines come before channel lines, which come before row lines; a line out of that order is refused.
No line is longer than 1 MiB.

**Numbers.** The writer emits each `f64` in Rust's shortest round-trip decimal form, which never uses an
exponent and parses back to the same bits (`-0` stays `-0`). The reader accepts any decimal `f64` spelling,
including exponents; the writer's form is canonical, so parse → write → parse is byte-exact.

**Fingerprint.** `regia_feel::feel_recording_schema_fingerprint()` states every rule above;
`cargo xtask check-formats` hashes it into `format-hashes.ron`.
