# `<id>.tool.toml`

One file per out-of-process editor tool (ADR-1523, ADR-15345, ADR-15361). The file name is `<id>.tool.toml`.
`regia_editor::tools::manifest` parses it. This file is not in `docs/formats/format-hashes.ron`.

Format 1 keys stay where they are (`id`, `name`, `version`, `description`, `[launch]`, `[scope]`,
`[[provides]]`, `[panel]`). A format-1 file that does not set a format-2 key loads unchanged.

Format 2 is the newest format this editor reads. It adds the optional table `requires` (ADR-15361)
and three optional `[launch]` keys, `restart`, `heartbeat_secs` and `limits` (ADR-15345). A format-1
file that sets `requires` is refused (`format 1 sets format-2 key \`requires\`; use format = 2`), and
one that sets a new `[launch]` key is refused with "it needs `format = 2`". Unknown keys are
refused. A `format` above 2 is refused as newer than this editor reads (2).

| Key | Meaning |
|---|---|
| `format` | `1` or `2` |
| `requires` | format 2 only. Optional table. |
| `requires.regia` | optional string. A semver range, for example `>=0.9.4, <0.10`. Empty or not a range fails validation. Absent means any editor version. |
| `launch.restart` | format 2 only. `"never"` (default) or `"on-crash"`: relaunch after 1 s, 5 s and 30 s. |
| `launch.heartbeat_secs` | format 2 only. 5 to 3600. A tool silent for this long counts as hung and is killed. Absent means no check. |
| `launch.limits` | format 2 only. Optional table: `memory_mb` (16 to 1048576) and `cpu_secs` (1 to 604800). |

A tool discovered from a folder uses `requires.regia`. A tool discovered from an enabled
out-of-process add-on ignores `requires` and uses the package `[engine]` window
(`min_version` and `max_version`, inclusive; both absent means any version). Outside the range
or the window the tool stays listed and is not launchable. The one reason is
`editor <version> is outside the range \`<req>\``, or `editor <version> is older than this
add-on requires (<min>)`, or `editor <version> is newer than this add-on allows (<max>)`.
Launch answers `tool_version_range`.

The launch environment includes `REGIA_EDITOR_VERSION` (this editor crate's package version).
A manifest `[launch.env]` must not set that name.

Discovery order, first id wins:

1. `<project>/.regia/tools/`
2. `<user dir>/tools/`
3. `[[editor_tool]]` manifests of enabled add-ons (`tools/<id>.tool.toml` inside the package)
4. each directory of `REGIA_TOOL_PATH`
