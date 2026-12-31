# Compact agent surface

Four extension methods for a small-context model: `compact.look`, `compact.query`, `compact.act` and `compact.undo`. They are compiled with the `compact-surface` feature of `regia_agent` and registered by `install_compact_surface`. They are not in the built-in method table until that call.

The scene they edit is a map of integer boxes. It is not the ECS world. An act does not call another method. The design is `docs/specs/agent-compact-surface.md` (ADR-15789).

Permission: `compact.look` and `compact.query` need `read`. `compact.act` and `compact.undo` need `edit_scene`.

## `compact.look`

Params: `null` or `{}`.

```text
{"method":"compact.look","params":null}
```

```json
{"count":1,"objects":[{"id":"a","x":0,"y":0,"z":0,"hx":1,"hy":1,"hz":1}],"quad":null}
```

Objects are in id order. `quad` is null until the host stores four thumbnails. Then it is `{ "width", "height", "bytes" }` for the packed image: front and side on the top row, top and perspective on the bottom row. `bytes` is the buffer length, not the pixels.

## `compact.query`

`kind` is required.

| `kind` | Other fields | Result |
|---|---|---|
| `gbnf` | none | `{ "gbnf" }` the act grammar |
| `map` | none | `{ "look", "query", "act", "undo", "methods" }` counts over the built-in table |
| `method` | `name` | `{ "name", "tool", "mutating", "permission", "description" }` |
| `clearance` | none | `{ "id_a", "id_b", "distance_sq", "distance_floor" }` |
| `section` | `axis` (`x`, `y` or `z`), `at` (integer) | `{ "axis", "at", "rects", "outline" }` |

An extra field is `compact_unknown_field`. An unknown kind is `compact_unknown_kind`. An unknown method name is `compact_unknown_method`.

A built-in method maps to one tool. A `.` segment of `undo`, or a segment that starts with `undo_` or ends with `_undo`, is undo (`terrain.undo_grass_density` is undo). Otherwise a mutating method is act. Otherwise a `.` or `_` segment equal to `distance`, `clearance`, `section`, `measure`, `overlap`, `bounds`, `ray`, `pick`, `query`, `intersect`, `contact` or `nearest` is query (`pickup` is not `pick`). Everything else is look.

Clearance is the squared Euclidean gap between two boxes. Overlap or a touching face is `0`. Fewer than two objects is `compact_need_two_objects`. The pair is the lexicographically smallest minimum, with `id_a` before `id_b`.

A section is the outline of the union of rectangles cut by the plane `axis = at`. A shared full edge is not in the outline. A plane that misses every box returns an empty `rects` and `outline`.

```text
{"method":"compact.query","params":{"kind":"clearance"}}
```

```text
{"method":"compact.query","params":{"kind":"section","axis":"z","at":0}}
```

## `compact.act`

One act is the params object. A batch is `{ "acts": [ ... ] }` and then `acts` is the only key.

```text
{"method":"compact.act","params":{"verb":"spawn","id":"a","x":0,"y":0,"z":0,"hx":1,"hy":1,"hz":1}}
```

```text
{"method":"compact.act","params":{"acts":[{"verb":"move","id":"a","x":1,"y":0,"z":0},{"verb":"remove","id":"b"}]}}
```

`spawn` inserts a box. `move` changes the center and keeps the half extents. `remove` deletes the id. Ids match `[a-z][a-z0-9_]{0,15}`. Centers are within `±1000000`. Half extents are `1..=1000000`. The grammar export requires this key order. The JSON parser accepts any order and rejects an unknown key.

A batch is all or nothing. The scene stores the canonical bytes before the first act. If a later act fails, those bytes are decoded and encoded again, and the call fails with `compact_batch_rolled_back`. `data.index` is the act that failed and `data.cause` is that act's code. The world bytes match the checkpoint. An empty batch does not push a checkpoint.

Success:

```json
{"applied":true,"objects":1,"undo_depth":1}
```

`applied` is the boolean true. A batch holds at most 64 acts. The scene holds at most 256 objects.

## `compact.undo`

Params: `null` or `{}`.

```text
{"method":"compact.undo","params":null}
```

Restores the objects to the checkpoint before the last successful batch. The checkpoint is decoded and checked by encoding it again. Success returns `{ "objects", "undo_depth" }`. An empty stack is `compact_no_checkpoint`.

## Error codes

| Code | JSON-RPC | When |
|---|---|---|
| `compact_unknown_verb` | -32602 | `verb` is not `spawn`, `move` or `remove` |
| `compact_unknown_object` | -32602 | `move` or `remove` names a missing id |
| `compact_duplicate_id` | -32602 | `spawn` names an id that already exists |
| `compact_bad_id` | -32602 | The id is not `[a-z][a-z0-9_]{0,15}` |
| `compact_bad_number` | -32602 | A number is not an integer that fits `i32` |
| `compact_bad_extent` | -32602 | A half extent is outside `1..=1000000` |
| `compact_coord_range` | -32602 | A center is outside `±1000000`, or the center plus the half extent overflows |
| `compact_empty_batch` | -32602 | The batch has no acts |
| `compact_batch_too_long` | -32602 | More than 64 acts |
| `compact_too_many_objects` | -32602 | A spawn would pass 256 objects |
| `compact_batch_rolled_back` | -32602 | An act failed and the batch was restored (`index`, `cause`) |
| `compact_no_checkpoint` | -32001 | `compact.undo` with an empty stack |
| `compact_unknown_kind` | -32602 | `kind` is not one of the five kinds |
| `compact_unknown_method` | -32001 | `kind` `method` names a method outside the built-in table |
| `compact_bad_axis` | -32602 | `axis` is not `x`, `y` or `z` |
| `compact_need_two_objects` | -32602 | Clearance with fewer than two objects |
| `compact_bad_image` | -32602 | A thumbnail is not `width * height * 4` bytes |
| `compact_image_size` | -32602 | A thumbnail edge is outside `1..=256` |
| `compact_unknown_field` | -32602 | A field the call does not accept |
| `compact_bad_args` | -32602 | A required field is missing, or params is not an object |
| `compact_restore_mismatch` | -32603 | A checkpoint did not round-trip |
| `compact_bad_checkpoint` | -32603 | The checkpoint is not a compact snapshot |

## Grammar

`compact.query` with `kind` `gbnf` returns a grammar of one act. A local model in grammar mode can emit only a `spawn`, `move` or `remove` object with the key order above, integer tokens without leading zeros, and ids of a lowercase letter plus lowercase letters, digits and `_`. The parser, not the grammar, caps the id at 16 characters. The grammar does not describe the rest of the method table.
