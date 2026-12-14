# Editor extension HTTP access

`editor.extension_http` requires `tools`. It is off by default and editor-only.
Native extensions remain trusted code; HTTP grants limit this transport only.

1. Call `editor.extension_http { "action": "start", "methods": ["editor.get_selection"] }`.
   The response contains `running`, `url`, `methods` and a newly minted `token`.
   Keep that token in memory and do not put it in source control or logs.
2. Send one POST to that URL, with `Authorization: Bearer <token>`,
   `Content-Type: application/json`, and a correct `Content-Length`:
   `{"jsonrpc":"2.0","id":1,"method":"editor.get_selection","params":{}}`.
   The JSON-RPC result preserves the id and uses normal project permissions,
   parameter gates, rate limits, audit and provenance (`extension:http`).
3. `editor.extension_http {}` returns status and the grant list, without secrets.
4. `editor.extension_http { "action": "stop" }` revokes the listener and clients.
   A subsequent start uses a different port and credential. Already committed
   work is retained; dropping a reply does not undo it.

Only numeric IPv4 loopback is bound. No remote-bind setting, CORS, batches,
notifications, event stream, wildcard or endpoint-management-method grant exists.
Grant 1–64 exact registered names. Granting a method delegates its documented
behavior, including calls it makes internally; this is not a sandbox. Use the
smallest set the extension needs. Endpoint control cannot be granted back to it.

Limits: 16 clients, 64 KiB body, 16 KiB head, four accepts and four dispatches per
update, one request per connection, 30-second total connection lifetime. Both
standard editor hosts pump the listener. Custom hosts call
`regia_editor::extension_http::tick` once per update. Deferred results are polled
without blocking; a connection that reaches its lifetime closes.

Agent errors: `http_bad_params` (correct action/types), `http_bad_capabilities`
(supply a nonempty exact known list), `http_already_running` (stop first),
`http_io` (check local socket availability), `http_capability_denied` (request a
new reviewed grant). HTTP refusals use the shared [HTTP transport](mcp-http.md)
reason codes for bad Host/Origin, token, size, framing and media type. Additional
codes: `http_extra_bytes` (send one request), `http_request_required` (send a
request with a string/integer id), `http_bad_request` (object params required), `http_reply_closed`
(the deferred dispatcher closed; inspect editor status before retrying).
No CORS headers are emitted. HTTP errors are JSON with `error.reason`;
admitted calls answer 200 with their JSON-RPC result or error.

Acceptance: `cargo test -p regia_editor --test parity_nice_b` drives real loopback
sockets and the registered methods, without a GPU or golden images.

The windowed host schedules a 16 ms repaint while this explicitly enabled
listener is active, so HTTP requests also progress when the editor was idle.
Custom egui hosts can use `regia_editor::extension_http::frame_tick`; other hosts
call `tick` at their chosen update cadence. Stopping removes this polling work.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.extension_http
```
