# Agent tool list

`regia mcp` lists every tool in a short form, and an agent reads the full entry of the ones it
needs. Compact mode goes further and lists only a few tools.

## The default list: short entries

`tools/list` gives each tool a one-line summary (at most 120 bytes), and for each parameter its
name, type and allowed values, plus which parameters are required. The parameter descriptions, the
rest of the tool's description, its result, errors and limits are one call away:

```text
agent.describe_tool {"name":"scene.spawn"}
```

`find_tool`, `describe_tool`, `call_tool`, `toolsets`, `find_methods`, `reply_page` and `steps` keep
their full entries in the list, because an agent needs them to get to the others.

A client that wants every entry in full asks for it:

```sh
regia mcp --project . --full-schemas
```

or in `.regia/agent.toml`:

```toml
[mcp]
full_schemas = true
```

`agent.schema` always answers full entries, over MCP and over the WebSocket.

## Read-only marks

Every method has a mark: `read_only` in `agent.schema`, `agent.describe_tool` and `agent.find_tool`,
and the MCP `readOnlyHint` annotation in `tools/list`. It is true when the call changes nothing and
needs only the `read` permission. It comes from the same table as the permission check, so a session
with `read_only = true` admits exactly the marked methods and `agent.call_tool` and `agent.steps`.
Those two carry other calls: they have no mark, and each call they carry is checked by itself. The
methods of running tools (`tool.<id>.<name>`) are never marked, because they are called through
`editor.tool_call`, which needs the `tools` permission.

## Finding a tool

```text
agent.find_tool {"query":"shadow","limit":20}
agent.find_tool {"toolset":"rendering","read_only":true}
agent.find_tool {"tag":"hitches"}
```

`agent.find_tool { query?, toolset?, tag?, read_only?, limit? }` answers
`{ tools: [{ name, tool, summary, permission, read_only, toolsets, tags, aliases? }], total }`.

- `query` ranks the whole surface (built-in, host and provided methods) by method name, old name,
  MCP tool name, one-line summary, then guide-topic keywords. It is deterministic and offline (no
  model calls). An exact name match outranks a name prefix, which outranks a name substring, an MCP
  tool-name substring, a summary substring, then a guide-topic keyword match; ties break by method
  name.
- `toolset` keeps the methods of one toolset (a name `agent.toolsets` lists).
- `tag` keeps the methods one guide topic names (a topic name `agent.guide` lists). An entry's
  `tags` are those topics.
- `read_only` keeps the methods with this value of the mark.

Filters combine, and a filter without a `query` lists its whole group by name. A call with neither
is refused. Results default to 20 and cap at 100; `total` counts every match. The search enables
nothing and changes no selection.

## Reading and calling a tool

```text
agent.describe_tool {"name":"render.set_contact_shadows"}
agent.call_tool     {"name":"scene.spawn","params":{...}}
```

- `agent.describe_tool { name }` returns one method's full schema entry (params, result, permission,
  mark, contract: example/errors/limits/cost) plus a `guide` excerpt `{ topic, summary }`: the guide
  topic that names the method. `name` is a method name (`scene.spawn`), an MCP tool name (`spawn`),
  an old name or a provided `tool.<id>.<name>`.
- `agent.call_tool { name, params? }` calls the named method through the target's own scope,
  permission, contract, rate-limit, audit and provenance checks, exactly as a direct call. Its own
  size caps and the golden-path guard run on the envelope first. An unknown name answers `F0003`
  (JSON-RPC `-32001`), the same code as `agent.describe_tool`, not `F0008`. A caller that may call
  nothing (`seat_off`, `seat_grant_revoked`) gets that refusal for an unknown name too. A provided
  `tool.<id>.<name>` becomes `editor.tool_call { tool, method, params }` and answers on the tool's
  own schedule (so a long tool answer is not blocked).

## Old names

A renamed method keeps answering to its old name in a direct call, `agent.call_tool`,
`agent.steps`, `agent.describe_tool` and `agent.schema { method }`, with the checks of the method it
stands for. The list holds the method once, under its new name, and the entry's `aliases` names the
old ones. A host game adds an old name for a method it registered:

```rust,wrap
# let mut app = regia_app::App::new();
# app.world_mut().init_resource::<regia_agent::extension::AgentExtension>();
app.world_mut()
    .resource_mut::<regia_agent::extension::AgentExtension>()
    .alias("game.old_name", "game.new_name");
```

An alias never hides a real method, does not lead to another alias, and cannot stand for
`agent.call_tool` or `agent.steps`.

## Unknown parameters

A key the method does not list is refused before the method runs, so a misspelled parameter is not
silently ignored. The refusal is `F0002`, its message names the key and suggests the nearest listed
one, and `data.param` holds the key. A few methods check their own keys and answer their own
documented code instead. `timeout_ms` is accepted by every method. A method a plugin registered
(`plugin.<id>.<name>`) is checked against that plugin's own parameter schema.

## Long replies

One tool reply holds at most 64 KiB of text. A longer one answers two text blocks: a notice, and the
first part of the reply.

<!-- not-a-request -->
```json
{"capped":true,"reply":"r3","total_bytes":231904,"offset":0,"next_offset":65312,"next":"call reply_page with this reply and offset = next_offset for the next part; the method does not run again"}
```

```text
agent.reply_page { "reply": "r3", "offset": 65312 }
```

answers the next notice and part. `next_offset` is null on the last part, and the parts joined are
the whole reply. The session keeps its last 8 long
replies (64 MiB together, the newest always); an older id answers `F0003`, and the method has to be
called again. A narrower call (a filter, a limit, one entity) is usually better than paging.

`regia mcp --max-reply-bytes N`, or `max_reply_bytes = N` under `[mcp]`, sets the cap (at least
4096). Images are not counted, resources are not capped, and a WebSocket reply is always whole, so
`agent.reply_page` over the WebSocket answers `F0003`.

## Compact mode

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
handshake: the "status" of a compact session), each with its full entry. The client discovers and
drives everything else through the three tools, `reply_page` included.

## Provided methods of running tools

Out-of-process editor tools (ADR-1523) declare the methods they provide in their manifest. Those
methods appear in `agent.schema` and in `find_tool`/`find_methods` under the qualified name
`tool.<id>.<name>` (ADR-1554), with the declared description and permission, while the tool's
process is live; they drop when the tool stops. So an agent finds "what does this tool provide"
without knowing the tool id first, and calls it through `agent.call_tool` (or `editor.tool_call`).

## Errors

| Code | Meaning and recovery |
|---|---|
| `F0002` | Bad parameters: a key the method does not list (`data.param`); no `query` and no filter; an unknown `tag`; an empty `query`/`name`; `params` that is not an object; an `offset` that is not a part's `next_offset`. |
| `F0003` | Unknown tool (run `agent.find_tool` to list methods), or a `reply` that is no longer kept (call the method again). |
| `unknown_toolset` | No toolset has this name; `agent.toolsets` with `action: "list"` lists them. |
| `tool_scope_denied` / `F0012` | The target method is outside the caller's scope or permission; grant it in `.regia/agent.toml`. |

`agent.call_tool` cannot target itself, `find_tool` or `describe_tool`.
