# `config/test_presets.ron`: saved test presets (v1)

Code: `regia_framework::functional::presets`. Decision: ADR-15233.

A preset names a selection of functional tests plus the Tests panel's view of them and the run
settings. The editor writes the file for the open project. `regia test --preset NAME` reads the
same file and runs the tests the level has, in the level's discovery order.

```ron
(
    format_version: 1,
    presets: [
        (
            name: "Doors",
            selection: ["door_opens", "door_locks"],
            filter: "door -slow",
            statuses: (passed: false, skipped: false, not_run: false),
            group: tag,
            run: (repeat: 2, stop_on_failure: true, isolated_reload: true),
        ),
    ],
)
```

`format_version` is required and is read before the typed parse. Unknown fields are refused. The
file is at most 1 MiB. A field left out of `statuses`, `group` or `run` keeps its default (every
status shown except `has_warnings`, group `path`, repeat 1, no stop, no reload). `selection` empty
means every enabled test. `group` is `path`, `tag`, `level` or `result`.

`name` is not blank, at most 128 bytes, has no control characters, is not `All`, `Failed last run`
or `Smoke` (those three are built in and are not stored), and is unique in the file. A selected
test name is not empty. `repeat` is 1 to 100.

The file is written atomically (a temporary file in the same directory, then rename). A missing
file is an empty preset list. A file this build cannot read, including a newer `format_version`,
is left unchanged. Version **1**; shape hashed by `cargo xtask check-formats` (name `test-presets`).
No older version exists, so there is no migrator.
