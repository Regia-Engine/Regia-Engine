# MCP diagnostics push

`regia mcp` serves two subscribable resources (specs/23 § 3.7):

| URI | Body |
|---|---|
| `regia://logs/recent` | The `logs.read` result. |
| `regia://diagnostics/latest` | `{ editor, lua, build }`. `editor` is `editor.diagnostics`, `lua` is `lua.errors`, and `build` is `{ diagnostics }` from `editor.code_status`. A method the attached app does not serve is JSON null. |

`resources/read` always returns the latest document. `resources/subscribe` and
`resources/unsubscribe` take `{ "uri": "regia://diagnostics/latest" }` (or `regia://logs/recent`).
The server advertises `resources.subscribe`. After subscribe, the first read is the baseline. A
later error-level change waits until the body has been quiet for one second, then the server sends
one `notifications/resources/updated` for that URI. Another identical body does not notify again.
Info log lines and GPU frame counters are not error-level, so they do not notify. A warning-only
build diagnostic does not notify. An error diagnostic, a Lua error, a crash block, a GPU suspect
list, or a status that names a failure does.

The legacy `ferrite://` scheme subscribes to the same two resources.

The documents open in the editor are resources too, `regia://documents/{id}`, which can be read but not
subscribed to ([Open documents](agent-resources.md)).

Streamable HTTP (`regia mcp --http`) has no server-to-client event stream, so the push notification
is delivered on stdio. `resources/read` still works over HTTP.

A hosted child that wants the same errors without polling sends one line:

<!-- not-a-request -->
```json
{"kind":"accepts","kinds":["diagnostics"]}
```

`kinds` holds 1 to 32 names, each 1 to 32 bytes, with no whitespace. Any other shape stops the
session. After a Lua error, a failed hot reload, or a build error, and only if this child listed
`diagnostics`, the editor writes:

<!-- not-a-request -->
```json
{"kind":"diagnostics","errors":1,"first":{"mod":"game","call":"update","code":"lua_runtime","message":"nil index"}}
```

`errors` is how many error-level items are current. `first` is the first of them. A build error's
`first` object carries `level`, `message`, `file` and `line`. The same one-second quiet window
applies, so a burst produces one line.

## Errors

Subscribe and unsubscribe of any other URI fail as an MCP resource-not-found error. There is no
new protocol reason code. An invalid `accepts` line stops the hosted session the same way an
invalid `message` or `plan` does.

## Example calls

<!-- not-a-request -->
```json
{"jsonrpc":"2.0","id":1,"method":"resources/subscribe","params":{"uri":"regia://diagnostics/latest"}}
```

<!-- not-a-request -->
```json
{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"regia://diagnostics/latest"}}
```

<!-- not-a-request -->
```json
{"jsonrpc":"2.0","id":3,"method":"resources/unsubscribe","params":{"uri":"regia://diagnostics/latest"}}
```
