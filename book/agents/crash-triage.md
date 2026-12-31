# Crash triage and grouping

`regia logs crash-triage PATH... --json` reads extracted crash bundles, JSON crash files,
ZIP bundles and split ZIP uploads with the same bounded, non-extracting reader as `logs triage`.
Directories group text members by their parent directory. JSON files containing `panic` or
`message` each form a separate bundle. An archive is one bundle. No upload occurs.

The read-only protocol surface takes supplied text, with no filesystem access:

```json
{"method":"logs.triage","params":{"mode":"crashes","bundles":[{"name":"tester-a","files":{"panic.txt":"index out of bounds: len 4 index 8","backtrace.txt":"0: std::panicking::begin\n1: regia_game::tick::h1234567890 at src/game.rs:15","build.toml":"version = \"1.0\""}}]}}
```

The result contains `reports` and `groups`. Every report has `panic_kind`, `top_frame`, `version`,
`dedupe_key`, `system` and `missing`; the missing list explicitly names absent sections.
Groups carry `dedupe_key`, `count`, and the source bundle names. Grouping ignores stack addresses,
frame indices, source locations and Rust symbol hashes; versions stay separate. Project frames
containing `regia` take priority, then the first non-runtime frame, then the first frame.
Stripped stacks cannot reliably identify the owning project; keep symbols with release builds.
All output uses the existing privacy scrubber before grouping.

Kinds, in precedence order: `divide-by-zero`, `index-out-of-bounds`, `unwrap-none`, `unwrap-err`,
`expect-failed`, `assert-failed`, `stack-overflow`, `out-of-memory`, `overflow`, `already-borrowed`,
`poisoned-lock`, `not-implemented`, `unreachable`, `abort`, `explicit-panic`, `other`, `unknown`.

Supported section names include panic/message/crash text, backtrace/stacktrace/trace text, and
build TOML/text. JSON uses `panic` or `message`, `backtrace` or `frames`, `build.version`, `system`.
Regia's sectioned `crash-*.txt` is also accepted. Missing sections do not turn into made-up values.
The panic text comes from `panic.json`, then `crash.json` (each only when it holds a non-empty
`panic`, `message`, `msg` or `error`, so a metadata-only `crash.json` never hides a `panic.json`;
that file also supplies the backtrace and build), then `panic.txt` (or `panic.log`,
`message.txt`, `crash.txt`, `crash.log`), then sectioned `crash-*` text, and only then from any
other JSON member with a top-level `panic` or `message`; a `notes.json` or `summary.json` message
never replaces the crash's own panic text. A `crash-*.json` object is read as JSON, not as text.

Errors use the existing codes `logs_triage_input`, `logs_triage_path`, `logs_triage_limit`,
`logs_triage_empty`, plus the CLI reader's `logs_triage_io`, `logs_triage_archive`,
`logs_triage_parts`, `logs_triage_output_exists`. At most 4096 input members and 64 MiB of
text by default; `settings.max_bytes` and `settings.max_files` can tighten the protocol limits.
CLI exit 0 means triage completed; exit 2 means it could not read or analyze the input.
`--out NEW_DIR` publishes `report.json`; it refuses existing directories.

Validation: `cargo test -p regia_agent_content --lib release_tools` and
`cargo test -p regia_cli --bin regia commands::logs`.

`project_markers` optionally replaces the default `regia` symbol substring with up to 64
nonempty, ASCII case-insensitive project substrings (at most 256 bytes each). For example,
`"project_markers":["my_game::"]` selects game code ahead of third-party dependencies.
Groups are ordered by descending count, then key; bundle names are sorted.
Reports also include scrubbed `panic_message`, `frames`, `gpu`, `driver`, `tier`,
`log_lines` and up to three recent `log_errors`.

The CLI equivalent is `--project-markers my_game::,regia`; it applies only to crash mode.

Runtime helper frames are excluded before project-marker matching, even when a generic
argument names project code (for example `std::panicking::begin_panic::<my_game::Error>`).
Trait impls on runtime types count as runtime too
(`<alloc::vec::Vec<my_game::Item> as core::ops::index::Index<usize>>::index`, also behind `&`,
`&mut` or `dyn`), while an impl on a project type (`<my_game::Item as core::fmt::Debug>::fmt`)
stays project code.
If every frame is a runtime helper, the first frame remains the final fallback.
