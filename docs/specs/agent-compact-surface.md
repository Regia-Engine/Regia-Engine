# Compact agent surface

Status: proposed (ADR-15789). Crate: `regia_agent`, Cargo feature `compact-surface` (off by default).

A small-context model gets four tools instead of the full method table. The tools are extension methods. They exist only when the feature is compiled and a host calls `install_compact_surface`. They are not rows of `schema::METHODS` and `AgentPlugin` does not register them.

The prototype scene is a map of integer boxes. It is not the ECS world. An act does not call another agent method.

## Tools

| Tool | Method | Permission | Mutating | What it does |
|---|---|---|---|---|
| look | `compact.look` | `read` | no | List boxes. When the host stored thumbnails, report the packed image size. |
| query | `compact.query` | `read` | no | Grammar, tool counts, one method card, clearance, or a section outline. |
| act | `compact.act` | `edit_scene` | yes | Apply one act or a batch. A failed batch restores the checkpoint. |
| undo | `compact.undo` | `edit_scene` | yes | Restore the scene to the checkpoint before the last successful batch. |

`compact.look` and `compact.undo` take `null` or `{}`. Any other field is `compact_unknown_field`. A non-object is `compact_bad_args`.

## Mapping a built-in method onto a tool

`tool_for_method` reads `schema::METHODS`. The rules, in order:

1. Undo, when any `.` segment is `undo`, starts with `undo_`, or ends with `_undo`. This catches `terrain.undo_grass_density`. A name that merely contains the letters `undo` is not undo.
2. Act, when the method is mutating and rule 1 did not match.
3. Query, when a `.` or `_` segment equals one of: `distance`, `clearance`, `section`, `measure`, `overlap`, `bounds`, `ray`, `pick`, `query`, `intersect`, `contact`, `nearest`. Segment equality is exact, so `pickup` is not `pick`.
4. Look, otherwise.

`compact.query` with `{ "kind": "map" }` returns the four counts and their sum. `{ "kind": "method", "name": "<method>" }` returns that method's tool, mutating bit, permission name and description. An unknown name is `compact_unknown_method`.

## Act schema

One act is one object. A batch is `{ "acts": [ ... ] }` and `acts` is then the only key.

| Verb | Fields, in grammar order |
|---|---|
| `spawn` | `verb`, `id`, `x`, `y`, `z`, `hx`, `hy`, `hz` |
| `move` | `verb`, `id`, `x`, `y`, `z` |
| `remove` | `verb`, `id` |

The JSON parser accepts keys in any order and rejects an unknown key or a missing field. The grammar export requires the order above, so a local model in grammar mode can emit only that order.

Ids match `[a-z][a-z0-9_]{0,15}` (length 1..=16). The grammar's `idtail` is unbounded; the parser rejects a longer id with `compact_bad_id`.

Integers are JSON integers (`as_i64`). A float is `compact_bad_number`. The grammar accepts `0` or an optional `-` plus `[1-9][0-9]*` (no leading zeros, no `-0`). Half extents use `extent`, which is that positive form, so `0` is not an extent. The parser requires each half extent in `1..=1_000_000` (`compact_bad_extent`). A center must satisfy `|c| <= 1_000_000`, and `c + h` and `c - h` must fit in `i32` (`compact_coord_range`).

A batch holds at most 64 acts (`compact_batch_too_long`). The scene holds at most 256 objects (`compact_too_many_objects`). An empty batch is `compact_empty_batch` and does not push a checkpoint. A parse error rejects the batch before any edit.

## Grammar export

`export_act_gbnf` returns one act in the llama.cpp GBNF dialect: `root`, alternatives, juxtaposition, quoted terminals, character classes, `*`, `+`, `?` and groups. `ws` is `[ \t\n\r]*` and may be empty. `gbnf_accepts` interprets that text with a separate matcher. It does not call the JSON parser. An input longer than 8192 bytes is not a match. The matcher reports a distinct limit error when its work budget runs out, rather than treating that as a failed match.

`compact.query` `{ "kind": "gbnf" }` returns `{ "gbnf": "<grammar>" }`.

## Batch rollback

Before the first act of a batch that parsed, the scene encodes a snapshot: the bytes `CSW1`, a little-endian object count, then each object in id order (a length byte, the id, then `x y z hx hy hz` as little-endian `i32`). The undo stack is not part of those bytes.

Each act then edits the map. If an act fails, the scene decodes the before-bytes, encodes them again, and requires the same bytes. A mismatch is `compact_restore_mismatch` and the objects stay as the decoder left them only when the check passes; a decode failure is `compact_bad_checkpoint`. On a clean restore the call returns `compact_batch_rolled_back` with `index` (0-based) and `cause` (the failed act's code). The checkpoint is not pushed.

A successful batch pushes the before-bytes. The stack holds 32 checkpoints and drops the oldest. `compact.undo` pops one checkpoint, decodes it with the same re-encode check, and replaces the objects. The remaining stack is kept. A decode failure pushes the bytes back and leaves the objects unchanged. An empty stack is `compact_no_checkpoint`.

A successful act returns `{ "applied": true, "objects": <count>, "undo_depth": <n> }`. `applied` is the boolean true. A successful undo returns `{ "objects", "undo_depth" }`.

## Clearance

`compact.query` `{ "kind": "clearance" }` needs two objects (`compact_need_two_objects` otherwise).

On one axis the gap between closed intervals `[a0, a1]` and `[b0, b1]` is `b0 - a1` when `a1 < b0`, `a0 - b1` when `b1 < a0`, and `0` when the intervals overlap or touch. The squared distance is the sum of the three squared gaps, computed in `i64`. `distance_floor` is the floor of the square root (integer Newton iteration with truncating division). Overlap or touch is `0`.

Among equal gaps the lexicographically smallest pair wins, with `id_a < id_b`. The result is `{ "id_a", "id_b", "distance_sq", "distance_floor" }`.

Example: box `a` at center 0 with half extents 1, box `b` at center `(5, 0, 0)` with half extents 1. The x gap is 3 and the other gaps are 0, so `distance_sq` is 9 and `distance_floor` is 3.

## Section outline

`compact.query` `{ "kind": "section", "axis": "x"|"y"|"z", "at": <i32> }` cuts the scene with the plane `axis = at`. Any `i32` is a legal plane; a miss is an empty outline, not an error. An uppercase axis is `compact_bad_axis`.

A box hits the plane when `at` lies in the closed interval of its extent along that axis. The slice rectangle uses the other two axes: X maps `(y, z)`, Y maps `(x, z)`, Z maps `(x, y)`. Half extents are at least 1, so a slice has positive area. A zero-thickness rectangle would be invisible to the sweep below.

The outline is the contour of the union. Vertical edges at an event `u` are the symmetric difference of the coverage just left of `u` (`u0 < u` and `u1 >= u`) and just right of `u` (`u0 <= u` and `u1 > u`). Horizontal edges are the tops and bottoms of the merged `v` intervals on each band between events (`u0 <= ua` and `u1 >= ub`). Intervals merge when the next start is at or before the previous end. Collinear edges are then merged, zero-length edges are dropped, and endpoints are ordered so `(u0, v0) <= (u1, v1)`. The result is `{ "axis", "at", "rects", "outline" }`.

Two boxes that share a full edge produce four outer edges and no edge along the shared boundary. Two disjoint boxes produce eight edges.

## Four-view thumbnail

The host may call `CompactSession::set_views` with four equal RGBA8 thumbnails. `pack_quad` places them in one image, front and side on the top row, top and perspective on the bottom row. Each edge is `1..=256`. A mismatched byte length is `compact_bad_image`. `compact.look` then adds `quad: { "width", "height", "bytes" }` where `width` and `height` are the packed size and `bytes` is the buffer length, not the pixels. With no stored image, `quad` is null.

## Errors

Codes are lowercase ASCII, digits and `_`. Unknown object, unknown method and a missing checkpoint use JSON-RPC `-32001`. A bad checkpoint and a restore mismatch use `-32603`. Every other code uses `-32602`. A rolled-back batch also sets `data.index` and `data.cause`.

| Code | When |
|---|---|
| `compact_unknown_verb` | `verb` is not `spawn`, `move` or `remove` |
| `compact_unknown_object` | `move` or `remove` names a missing id |
| `compact_duplicate_id` | `spawn` names an id that already exists |
| `compact_bad_id` | The id is not `[a-z][a-z0-9_]{0,15}` |
| `compact_bad_number` | A number is not an `i32` integer |
| `compact_bad_extent` | A half extent is outside `1..=1000000` |
| `compact_coord_range` | A center is outside `±1000000`, or the center plus the half extent overflows `i32` |
| `compact_empty_batch` | The batch has no acts |
| `compact_batch_too_long` | The batch has more than 64 acts |
| `compact_too_many_objects` | A spawn would pass 256 objects |
| `compact_batch_rolled_back` | An act failed and the batch was restored |
| `compact_no_checkpoint` | `undo` with an empty stack |
| `compact_unknown_kind` | `kind` is not `gbnf`, `map`, `method`, `clearance` or `section` |
| `compact_unknown_method` | `kind: method` names a method that is not in the built-in table |
| `compact_bad_axis` | `axis` is not `x`, `y` or `z` |
| `compact_need_two_objects` | Clearance with fewer than two objects |
| `compact_bad_image` | A thumbnail's byte length is not `width * height * 4` |
| `compact_image_size` | A thumbnail edge is outside `1..=256` |
| `compact_unknown_field` | The object has a field that kind or verb does not accept |
| `compact_bad_args` | A required field is missing, or `params` is not an object |
| `compact_restore_mismatch` | Decoding a checkpoint and encoding it again did not reproduce the bytes |
| `compact_bad_checkpoint` | The checkpoint bytes are not a `CSW1` snapshot |

## What this prototype does not do

- Forwarding an act to the real dispatcher. That needs a re-entrancy and permission rule of its own.
- Rendering the four views on the GPU. The packer stores caller-supplied thumbnails.
- Binding the integer boxes to ECS entities.
- A grammar of the whole method table. One act is the schema a local model is constrained to.
- A content-format change. The snapshot bytes are an in-memory checkpoint, not a saved file.

The same inputs produce the same bytes: integer arithmetic, id order, and a lexicographic tie break.
