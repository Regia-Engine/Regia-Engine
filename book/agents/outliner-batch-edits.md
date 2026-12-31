# Outliner batch edits: rename many, delete referrers (agents)

Three Outliner edits work on many entities at once (ADR-13300, ADR-16857): **Rename selected…** renames
the selection by search and replace, **Name from content** names it after its meshes, materials and
components, and **Delete** warns when other entities still point at what is being deleted. Each is one
undo step on the editor's undo stack.

## `editor.outliner_rename_many`

The Outliner's row menu **Rename selected…** (and the command palette's `outliner.rename_many`) opens a
dialog with a live preview; this method does the same edit.

| Param | Kind | Meaning |
|---|---|---|
| `entities` | array | Entity ids, in counter order; absent = the editor selection. |
| `search` | string | What to replace; empty or absent = the whole name. |
| `replace` | string | The replacement. `{name}`, `{parent}`, `{kind}` and `{n}` are expanded; with `regex`, `$1` or `${group}` is a capture group. Other text in braces stays. |
| `regex` | boolean | The search is a regular expression (default false: plain text). |
| `match_case` | boolean | The search is case-sensitive (default true). |
| `counter_start` / `counter_step` / `counter_padding` | integer | `{n}` is `start + step × index`, zero-padded to `padding` digits (defaults 1, 1, 0; padding at most 16). |
| `case` | string | `keep` (default), `lower`, `upper` or `title`, applied last. |
| `preview` | boolean | Only plan: return the rows and rename nothing (default false). |

`{kind}` is the kind the Outliner row shows (`light`, `mesh`, …) or `entity`. An empty `search` with an
empty `replace` keeps every name. Use `${1}_{n}` for a capture followed by a counter: unbraced capture names also consume digits and underscores ([regex replacement format](https://docs.rs/regex/latest/regex/struct.Captures.html#method.expand)). In regex replacements `${name}` is a capture named `name`, while `{name}` is the entity-name token. `$$` escapes a literal dollar, so `$${name}` produces a dollar followed by the entity name.

It answers `{ rows: [{ entity, old, new, error }], renamed, preview, undoable }`. `error` is null, or a
row code:

| Row code | Meaning |
|---|---|
| `rename_empty` | The new name is blank. |
| `rename_unnamed` | The entity has no level name. |
| `unique_name_taken` | The entity has the unique-name marker and another marked entity would hold the same name after the batch (in the batch or outside it). Unmarked entities may share names. |

While any row has an error nothing is renamed: the call is `F0002` with
`data.outliner_error: "rename_many_rows_invalid"` and `data.rows`. Other refusals in
`data.outliner_error`: `rename_many_bad_regex`, `rename_many_bad_padding`; a missing entity or an empty
selection is `data.hierarchy_error` as on [hierarchy edits](hierarchy.md). `rename_failed` means an undo command could not be recorded; no names change.

```text
$ regia agent call editor.outliner_rename_many '{"entities":[4294967301,4294967302],"search":"^crate_(\\d+)$","replace":"{parent} crate {n}","regex":true,"counter_padding":2,"preview":true}'
→ {"rows":[{"entity":4294967301,"old":"crate_7","new":"Room crate 01","error":null},{"entity":4294967302,"old":"crate_9","new":"Room crate 02","error":null}],"renamed":0,"preview":true,"undoable":3}
```

## `editor.outliner_auto_name`

The Outliner's row menu **Name from content** (and the command palette's `outliner.auto_name`) names the
selection after what it is. This method does the same edit.

| Param | Kind | Meaning |
|---|---|---|
| `entities` | array | Entity ids, in numbering order; absent = the editor selection. |
| `preview` | boolean | Only plan: return the rows and rename nothing (default false). |

An entity is named after the first of these it has:

| `from` | The name |
|---|---|
| `mesh` | The mesh file without folder and extension (`assets/props/crate.glb` is `crate`), the named part of a `file.glb#mesh/Body` reference (`Body`), a built-in mesh (`Cube`) or the shape of a primitive (`Conical Frustum`). |
| `material` | The material file (`oak.material.ron` is `oak`), when no mesh gives a name. |
| `component` | The main component, as the Outliner's row icon shows it: `Point Light`, `Camera`, `Trigger`, … |
| `null` | Nothing to name it after, or no level name to change. The entity keeps its name and counts in `skipped`. |

A reference by asset id (`asset:…`) holds no readable name, so the next line of the table applies. Names
stay distinct: when any other entity of the level has the name, the next free number is added (`rock`,
`rock 2`, `rock 3`). An entity already named after its content keeps its name and number, so a second
call changes nothing and adds no undo step.

It answers `{ rows: [{ entity, old, new, from }], renamed, skipped, preview, undoable }`. A missing
entity or an empty selection is `data.hierarchy_error` as on [hierarchy edits](hierarchy.md), and
nothing is renamed.

```text
$ regia agent call editor.outliner_auto_name '{"entities":[4294967301,4294967302,4294967303]}'
→ {"rows":[{"entity":4294967301,"old":"Entity","new":"crate","from":"mesh"},{"entity":4294967302,"old":"Entity","new":"crate 2","from":"mesh"},{"entity":4294967303,"old":"Entity","new":"Point Light","from":"component"}],"renamed":3,"skipped":0,"preview":false,"undoable":4}
```

## `editor.delete_referrers`

Lists the entity fields of other entities (any reflected component field holding an entity, inside
structs, tuples, enums, lists and arrays) that point at the given entities or their descendants. Parent
and child links are not listed. Map and set entries, opaque values, unregistered components, and nesting deeper than 32 steps are not scanned. Read only.

| Param | Kind | Meaning |
|---|---|---|
| `entities` | array | Entity ids; absent = the editor selection. |

It answers `{ entities, referrers: [{ entity, name, component, field, target }] }`: `entity` and `name`
are the referrer, `component` its component's short type name, `field` the path inside it (`target`,
`extra[1]`; an `Option<Entity>` field is named without its variant, `maybe`), and `target` the entity it points at. A malformed parent cycle is refused with `data.hierarchy_error: "hierarchy_cycle"`, as on delete.

## `editor.delete` with `clear_references`

`editor.delete` (see [hierarchy edits](hierarchy.md)) now also answers `referrers` (as above, read before
the delete) and `cleared`. With `clear_references: true` those fields are cleared (`None` for an `Option<Entity>`, `Entity::PLACEHOLDER` otherwise; a list keeps its length) in the same undo
entry as the delete, so one undo restores both, pointing at the restored entities.

In the editor, Delete from the Outliner (key and row menu), the command palette and Edit ▸ Delete deletes at
once when nothing refers to the entities. Otherwise a warning lists the referrers and offers
**Delete and clear references**, **Delete anyway** and **Cancel**. `editor.menu_invoke { path: "Edit/Delete" }`
deletes without the warning.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.delete_referrers
```
