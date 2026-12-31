# Error codes

Every error of the agent protocol carries a stable code, and every method publishes the shape of its
answer. This page describes both, and what a set that changes nothing does to the undo history.

## The code of an error

`error.data.error_code` is always there, and it is always a code of one table:

```json,ignore
{
  "code": -32602,
  "message": "scene.query_entities has no parameter `limitt` (did you mean `limit`?)",
  "data": {
    "code": "F0002",
    "error_code": "unknown_param",
    "param": "limitt",
    "hint": "check the method's parameters in the agent guide"
  }
}
```

| Field | Holds |
|---|---|
| `error.code` | The JSON-RPC number: the class of the error |
| `data.error_code` | The stable code, as exact as the method can tell. Branch on this one |
| `data.code` | The field from before the table: an engine-wide `F0xxx` code, or a method's own code. It keeps its value |
| `data.hint` | What to do, where the method gives it |
| `data.param` | The parameter at fault, where there is one |
| `data.reason` | A method's own second code, where the method documents one |
| `data.own_code` | The `error_code` as it was sent, when that is an old name or a plugin's or host game's own code |

Codes come in two forms: `F` with four digits for the engine-wide ones ([Protocol](protocol.md#errors)
lists them), and lowercase ASCII letters, digits and `_` for the others, such as `unknown_param`.

An answer that is no error but reports a problem (a findings list, a job that failed) names codes
under the same key, `error_code`, or under the key its page documents. Those codes are in the table
too.

`.regia/agent/audit.jsonl` has the engine-wide or own code in `error_code` for every refused or failed
call.

## What a code means

```text
errors.explain {"code": "unknown_param"}
```

answers `{ code, jsonrpc, meaning, fix }`. It knows every code of the table, those that methods send
in `data.reason` included. An unknown code is `F0003`.

A method's own codes are in the `errors` list of its `agent.schema` entry. Any call can also answer
the codes of the checks before the method: `F0004` to `F0008`, `F0012`, and the parameter checks below.

## Codes never change

- A code keeps its meaning and its JSON-RPC number. It is not renumbered, reused or removed.
- New codes are added.
- A code that gets another name stays callable: `errors.explain` takes the old name, answers the
  current row and puts the old name in `alias`. `invalid_params` is an old name of `F0002`.
- A method that sent an old name in `data.code` still sends it there.

A code can be in the table without a call that returns it, because rows stay. `F0010` is one.

From Rust, `regia_agent::error_codes::error_codes()` is the table, `lookup(code)` finds a row by
current or old name, and `ALIASES` lists the old names.

## Parameter checks

These codes come with `data.param`, the name of the parameter, and with `data.code` `F0002`.

| `error_code` | Meaning |
|---|---|
| `unknown_param` | The method does not list this key. The message suggests a listed key with a similar name |
| `wrong_param_type` | The value has another JSON type; `data.expected` is the wanted one |
| `param_limit` | The value is over a limit of the method; `data.limit` is the limit |

A few methods answer an unknown key with a code of their own that their page documents. They name the
key in `data.param` as well.

## The shape of an answer

```text
agent.schema {"method": "scene.query_entities"}
agent.describe_tool {"name": "scene.query_entities"}
```

Both answer the entry of one method with `result_schema`, a JSON Schema of its answer. The full table
(`agent.schema {}`) leaves it out for size and keeps the one-line `result` text.

The schema says as much as that text does. A property without a type is one the text does not type, no
property is marked required, and more properties may come. Where the text is prose, the schema has only
a `description`. A plugin's method publishes the schema the plugin wrote.

## A set that changes nothing

An editor call that sets what is there already answers as usual and records no undo step:

```text
editor.set_property {"entity": 4294967301, "component": "Transform", "path": "translation.y", "value": 1.0}
editor.set_property {"entity": 4294967301, "component": "Transform", "path": "translation.y", "value": 1.0}
editor.undo {}
```

The second call adds nothing, so `editor.undo` takes back the first. Such a call also leaves the redo
branch and the unsaved mark alone, and its audit row has no `undo_entry`. In a transaction or a macro,
a group whose commands all change nothing records no step; a group with one real change records one.

Some commands cannot tell whether they change anything, such as one that runs a tool. They record a
step each time.
