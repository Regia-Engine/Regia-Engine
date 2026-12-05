# Level load timing

A scripted level load in the showcase sample records milliseconds from the load request to the interactive frame of the new level.

This is repository tooling. It adds no engine API and no agent method. Spec 06 § 4 budgets a sample level load at 1.5 s on desktop and 4 s on Android. `cargo xtask level-load` reads the sample's stamp so a later pass can fill that row. It does not move either budget. The CPU micro `level_10k_cooked_load` (spec 14 A2) is a different number.

The scripted stamp counts fixed steps of the showcase sample's 60 Hz clock. It is the same on every machine. A device pass that needs a wall-clock sample writes the same JSON field from its own measurement. This tool only reads the field.

## Write the stamp

```text
showcase --level-load-steps N --level-load-out FILE
```

No scene directory and no GPU. The load request is step 0. The interactive frame is `N` fixed steps later. The file is one JSON object:

```json
{"level_load_ms": 1500.0}
```

`level_load_ms` is `N * 1000 / 60`. Ninety steps is 1500. Zero steps is 0, which means the request frame is already the interactive frame. `N` above 5184000 (one day of steps) fails with `level_load_steps` and writes nothing.

## Read the stamp

```text
cargo xtask level-load FILE
```

One number on stdout, then exit 0. `1500.0` prints as `1500`. On failure the first line on stderr is a lowercase code, stdout is empty, and the exit code is 1. A missing field is never printed as 0.

| Code | Meaning |
|---|---|
| `missing_level_load_ms` | The JSON object has no `level_load_ms`, or the field is null. |
| `level_load_ms_not_a_number` | The field is present but not a finite JSON number. A string is not coerced. |
| `level_load_json` | The file is not JSON, or the value is not an object. |
| `level_load_unreadable` | The path could not be read. |
| `level_load_steps` | The showcase sample was asked for more than 5184000 fixed steps. |

An integer JSON number is accepted. Other fields in the object are ignored.
