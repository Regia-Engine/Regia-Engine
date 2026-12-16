# Agent tool list (compact mode)

Compact mode lets an agent work through a few tools instead of loading the full method table.
It is opt-in; the full list stays the default for existing clients.

```sh
regia mcp --project . --compact
```

or in `.regia/agent.toml`:

```toml
[mcp]
compact = true
```

With compact mode, `tools/list` answers only `find_tool`, `describe_tool` and `call_tool` plus the
always-on essentials `screenshot`, `wait_until`, `expect` and `hello` (the connection status
handshake — the "status" of a compact session). The client discovers and drives everything else
through the three tools.

## The three tools

```text
agent.find_tool    {"query":"shadow","limit":20}
agent.describe_tool {"name":"render.set_contact_shadows"}
agent.call_tool     {"name":"scene.spawn","params":{...}}
```

- `agent.find_tool { query, limit? }` ranks the whole surface — built-in, host and provided
  methods — by method name, MCP tool name, one-line summary, then guide-topic keywords. It is
  deterministic and offline (no model calls). It answers
  `{ tools: [{ name, tool, summary, permission, toolsets }] }`.
- `agent.describe_tool { name }` returns one method's full schema entry (params, result, permission,
  contract: example/errors/limits/cost) plus a `guide` excerpt `{ topic, summary }` — the guide
  topic that names the method. `name` is a method name (`scene.spawn`), an MCP tool name (`spawn`)
  or a provided `tool.<id>.<name>`.
- `agent.call_tool { name, params? }` calls the named method through the target's own scope,
  permission, contract, rate-limit, audit and provenance checks, exactly as a direct call. Its own
  size caps and the golden-path guard run on the envelope first. An unknown name answers `F0003`
  (JSON-RPC `-32001`), the same code as `agent.describe_tool`, not `F0008`. A provided
  `tool.<id>.<name>` becomes `editor.tool_call { tool, method, params }` and answers on the tool's
  own schedule (so a long tool answer is not blocked).

Ranking order: an exact name match outranks a name prefix, which outranks a name substring, an MCP
tool-name substring, a summary substring, then a guide-topic keyword match; ties break by method
name. Results default to 20 and cap at 100. The search enables nothing and changes no selection.

## Provided methods of running tools

Out-of-process editor tools (ADR-1523) declare the methods they provide in their manifest. Those
methods now appear in `agent.schema` and in `find_tool`/`find_methods` under the qualified name
`tool.<id>.<name>` (ADR-1554), with the declared description and permission, while the tool's
process is live; they drop when the tool stops. So an agent finds "what does this tool provide"
without knowing the tool id first, and calls it through `agent.call_tool` (or `editor.tool_call`).

## Errors

| Code | Meaning and recovery |
|---|---|
| `F0002` | Bad parameters: `query`/`name` must be non-empty; `params` must be an object. |
| `F0003` | Unknown tool; run `agent.find_tool` to list methods. |
| `tool_scope_denied` / `F0012` | The target method is outside the caller's scope or permission; grant it in `.regia/agent.toml`. |

`agent.call_tool` cannot target itself, `find_tool` or `describe_tool`.
