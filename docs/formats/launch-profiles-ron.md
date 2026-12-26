# Project launch profiles — v2

`config/launch_profiles.ron` is desktop tool data (ADR-7843, P-342, ADR-16404). It belongs to the
project and is never a runtime dependency. The shared loader is
`regia_asset_pipeline::launch_profiles::LaunchProfiles`; the editor manages it through
`editor.launch_profiles`. Unknown fields and duplicate names are refused. Version 1 loads with
the external-program fields empty and is written back as version 2. Versions other than 1 and 2
are refused. `upgrade-project` migrates version 1.

The two iOS targets are values added to version 1: no field changed and every earlier file reads as
before, so there is no migrator. An editor from before them refuses a file that names one as an
unknown target and leaves the file untouched.

```ron
(format_version: 2, profiles: [
    (name: "Desktop review", target: "standalone", build_profile: "dev", cook: "incremental",
     package: false, device: None, start_level: Some("levels/review.level.ron"),
     extra_arguments: ["--review", "two words"], program: None, working_directory: None,
     environment: []),
    (name: "External", target: "external", build_profile: "dev", cook: "skip",
     package: false, device: None, start_level: None,
     extra_arguments: ["--review"], program: Some("/opt/regia/game"),
     working_directory: Some("/opt/regia"),
     environment: [(key: "LOG", value: "1")]),
])
```

The scalar and argument fields are required; omitted `device`, `start_level`, `program` and
`working_directory` values default to `None`, and omitted `environment` defaults to an empty
list. Optional values use RON `None`/`Some(...)`. Names are unique and case-sensitive (1–128
bytes without control characters); there are at most 256 profiles and the document is capped at
4 MiB. Target is `standalone`, `android`, `external`,
`ios-simulator` or `ios-device`. Build-profile names use ASCII
letters/digits/underscore/hyphen (1–128 bytes). Cook is `incremental`, `full` or `skip`;
packaging can still cook required content. An external target ignores cook and package and
requires `program`. `package` is a boolean; `device` is an optional adb serial
(Android) or UDID (iOS). `start_level`
is an optional relative path under assets (no absolute prefix, backslash, colon, empty segment,
control character or `..`). `extra_arguments` is at most 128 tokens, each at most 4096 bytes
without NUL. Arguments retain token boundaries and are never shell commands.

`program` and `working_directory` are paths of 1–4096 bytes without control characters.
Absolute paths are allowed. `environment` holds at most 64 pairs. Each `key` matches
`[A-Za-z_][A-Za-z0-9_]*`, is at most 128 bytes, is unique, and is not `REGIA_AGENT_DIR`.
Each `value` is at most 4096 bytes without control characters. The launcher sets
`REGIA_AGENT_DIR` itself after these pairs.

The corpus fixture is hand-written in
`crates/regia_agent/tests/fixtures/format-corpus/launch-profiles/` and checked by the pipeline
format corpus test. The fingerprint covers the profile field list and the environment pair
field list; string choices above are validated by the loader. See [the agent contract](../../book/agents/editor-launch.md)
for execution limits, including deferred Android overrides.
