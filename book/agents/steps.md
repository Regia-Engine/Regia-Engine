# Step lists (`agent.steps`)

`agent.steps` runs an ordered list of method calls in one call: pause, step five frames, take a
screenshot, all in one round trip and, through `regia mcp`, behind one tool approval that names
every step (ADR-16282). The steps run in order. The list stops at the first step that fails and
answers every result so far, plus the failing step's error and index.

| Method | Permission | What it does |
|---|---|---|
| `agent.steps` | the highest of its steps | Run 1..=64 method calls in order; stop at the first error; answer every result. |

## `agent.steps`

```json
{ "steps": [
    { "method": "play.pause" },
    { "method": "play.step", "params": { "frames": 5 } },
    { "method": "seeing.screenshot", "params": { "format": "jpeg", "max_width": 512 } }
  ],
  "timeout_ms": 30000 }
→ { "ok": true, "completed": 3, "failed_step": null, "permission": "play",
    "results": [
      { "step": 0, "method": "play.pause", "result": { "paused": true, "frame": 1201 } },
      { "step": 1, "method": "play.step", "result": { "frame": 1206, "paused": true } },
      { "step": 2, "method": "seeing.screenshot",
        "result": { "width": 512, "height": 288, "mime": "image/jpeg", "jpeg_base64": "/9j/4AAQ...",
                    "scaled_from": [1920, 1080] } } ] }
```

Each step is `{ method, params? }`, where `params` is an object and an absent one means `{}`. A step can
be any method, including an extension's method or an `agent.call_tool` call, but not another
`agent.steps`: lists do not nest, and a nested list is refused before anything runs.

When a step fails, the list stops there:

```json
{ "steps": [
    { "method": "play.pause" },
    { "method": "seeing.screenshot", "params": { "format": "webp" } },
    { "method": "play.step", "params": { "frames": 5 } }
  ] }
→ { "ok": false, "completed": 1, "failed_step": 1, "permission": "play",
    "results": [
      { "step": 0, "method": "play.pause", "result": { "paused": true, "frame": 1201 } },
      { "step": 1, "method": "seeing.screenshot",
        "error": { "code": -32602, "message": "...", "data": { "code": "F0002", "hint": "..." } } } ] }
```

The call itself still succeeds: `ok` is `false`, `failed_step` is the index, and that step's entry
carries its error, exactly as the method would have answered it alone. The steps after it are not
run. Through `regia mcp`, a list with `ok: false` is an error tool result.

## Permissions

The whole list is checked before any step runs: every method must exist, and the session must
hold every permission the steps need (and a scoped token must allow every method). The answer's
`permission` names the highest class among them (read < play < assets < edit_scene < tools <
build < review). A session with `read_only = true` refuses a list that contains an edit with
`F0012`, naming the step (`data.step`), and runs none of it. Each step then goes through the
normal path again (scope, permission, contract limits, rate limit, audit log), so a list never
grants more than its steps would have alone.

Through `regia mcp` the list is one tool call, `steps`, and the client's approval prompt shows
the whole `steps` argument: every method and its parameters, in order.

## Waiting steps and the deadline

Steps that answer in a later frame (`play.step`, `play.wait_until`, a window
`seeing.screenshot`) block the list until they answer, not the app: the connection waits for each
answer before it sends the next step. One deadline covers the check and every step: `timeout_ms`
(default 60 s, at most 24 hours). A step still running at the deadline ends the list with an
`F0006` error in that step's entry. The step is then marked abandoned, so the app never runs it late.

## Transports

`agent.steps` runs over a WebSocket connection: `regia agent`, `regia mcp` and any WebSocket
client. The in-process and hosted transports answer one method per call and refuse it with
`F0004`. Run the steps one by one there.
