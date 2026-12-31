# Agent toolsets

Toolsets control which tools an MCP client loads. They do not grant permissions.
Without settings, `regia mcp` lists every tool, each as a short entry
([Agent tool list](agent-tools.md)).

```sh
regia mcp --project . --toolsets core,rendering
regia mcp --project . --toolsets core --tool-prefix game_ --max-protocol-version 2025-06-18
```

The schema generates one group per top-level namespace, including live editor
extensions. Built-in namespace membership is computed at compile time. Curated
profiles in `regia_agent/src/toolsets.toml` select schema names and prefixes:
`core`, `level-design`, `rendering`, `animation`, `audio`, `debug`, `build`.
`core` includes discovery, reflected types, screenshots, selection, undo/redo,
save, play/stop and the recovery switch. Undo history and `editor.undo_to` stay in core. It stays enabled in explicit selections.
Selecting a namespace enables every method in that namespace; profiles may overlap.
A method is enabled when any selected group contains it.

Project settings live in `.regia/agent.toml`, a settings file rather than a content format:

```toml
[toolsets]
enabled = ["core", "rendering"]

[mcp]
tool_prefix = "game_"
max_protocol_version = "2025-06-18"
```

Each CLI flag overrides its corresponding project key. A missing `enabled` key
means all tools; an empty array means core. Unknown or not-yet-registered names
in CLI or project `enabled` settings do not fail `tools/list`: known groups are
still listed, and unrecognized names are reported in `_meta.unknown_toolsets`
and logged to stderr until a live host registers them. Prefixes are concatenated literally:
`game_` makes `screenshot` become `game_screenshot`, including discovery tools.
Prefixes use ASCII letters, digits, underscores, hyphens or periods.
Method names and resource URIs keep their existing spelling. Initialize requests
with a protocol date above the configured cap are refused; this setting does not
add support for protocol versions the adapter does not implement.

An unreadable settings file, malformed TOML or an invalid MCP setting type refuses
MCP startup. Repair the file before retrying; a missing file uses defaults. This
keeps a bad settings file from silently discarding an explicit toolset selection.

## Discover and switch

```text
agent.toolsets {"action":"list"}
agent.find_methods {"query":"shadow","limit":20}
agent.toolsets {"action":"enable","names":["rendering"]}
agent.toolsets {"action":"disable","names":["rendering"]}
```

MCP tool names are `toolsets` and `find_methods`, with any configured prefix.
Search returns `{methods:[{name,summary,toolset,toolsets}]}` from the complete
schema, including disabled and live host methods. Names outrank summary-only
matches; exact names and namespaces rank ahead of substring matches. Results
break ties by method name; default limit is 20, capped at 100. Search changes
no selection. `agent.find_tool` searches the same methods with toolset, tag and
read-only filters ([Agent tool list](agent-tools.md)). `toolset` suggests a curated profile where available;
`toolsets` includes every matching group.

Changes affect the current MCP session, send one
`notifications/tools/list_changed`, and take effect on the next `tools/list`.
An unchanged selection sends no notification. HTTP sessions are independent;
notifications accompany the tool-call response as SSE messages. No settings file
is rewritten. Removing a profile can leave tools enabled through another group.

Disabled calls ask the attached host to check the requested method's permission
before returning `toolset_disabled`. The host's `agent.toolsets` supports the
optional `check_method` permission probe for that purpose; it executes no target
handler. Normal calls retain the existing dispatcher permission checks. JSON-RPC
WebSocket calls remain unfiltered; their discovery selection is informational
and does not change an MCP session's selection.

| Code | Meaning and recovery |
|---|---|
| `toolset_disabled` | Enable the profile named in the error with `agent.toolsets`. |
| `unknown_toolset` | Unknown group; call `agent.toolsets` with `action: "list"`. A rejected multi-name change applies nothing. |
| `protocol_version_too_new` | Initialize requested a version above `max_protocol_version`; use a supported version at or below it. |

`F0012` remains permission denied; `tool_scope_denied` remains the scoped-token refusal.
The permission probe checks method scope before looking up the target. Enabling `build` never grants the `build`
permission. An unavailable host returns its connection/permission failure before
a disabled-tool refusal, so the adapter never bypasses the authoritative check.

Existing onboarding keeps its current default. To opt into a small tool list,
include `"--toolsets", "core"` in the project's MCP entry's `args` array.

For new projects, `regia new "My Game" --mcp-core-toolsets` writes that entry
explicitly; without the flag project creation keeps its existing behavior.
