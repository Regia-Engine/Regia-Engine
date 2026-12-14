# API reference viewer (agents)

The editor's API reference documents three APIs from what the editor has built in, so it needs no
network and no project files (ADR-13556):

- **Agent methods**: every JSON-RPC method the editor answers, built-in and editor extensions, with
  its parameters, result, permission and (for built-in methods) the errors and cost from its
  contract.
- **Reflected types**: the components, resources and other named types in the editor's type
  registry, with their doc comments, fields and enum variants. A field marked `Hidden` for the
  inspector is left out. A type, field or variant with `@EditorStatus::Deprecated` or
  `@EditorStatus::Experimental` carries that badge.
- **The Lua mod API**: the `regia` table, `math.random`, `require`, `print`, the entity handle and
  vector methods, and the optional hooks a mod defines (see [Lua mods](lua-mods.md)).

The index is built the first time it is asked for and again when the type registry grows. Building
it and every search carry a `tracing` span (`api_reference_build`, `api_reference_search`).

## Entries

| `kind` | Id | Name |
|---|---|---|
| `agent_method` | `agent:<method>` | the method (`editor.select`) |
| `component`, `resource`, `type` | `type:<type path>` | the short path (`Door`) |
| `field` | `type:<type path>.<field>` (a variant's field: `type:<path>::<Variant>.<field>`) | `Door.speed` |
| `variant` | `type:<type path>::<Variant>` | `DoorState::Open` |
| `lua_function`, `lua_field`, `lua_method`, `lua_hook` | `lua:<name>` | `regia.spawn`, `regia.state`, `e:position`, `on_update` |

Groups come in that order; within a group entries are sorted by name, case-insensitively.

An entry's page is its `signature`, `summary`, `details` (parameter lines, result, permission,
errors and cost for a method; field lines for a struct; variant lines for an enum), `keywords`
(the MCP tool name for a method, the full type path for a type, the display name for a field),
`badges`, `example` and `members` (the ids of its fields or variants).

An agent method's example is the JSON-RPC call text: the params are its contract's example, or,
for a method without a contract, each required parameter set to an empty value of its kind (`""`,
`0`, `false`, `[]`, `{}`). A Lua item's example is a short snippet. Reflected types have none.

## Search

A query is trimmed and lowercased; its words are split on spaces. An entry matches when:

- every word is in its name, or
- every word is in one of its keywords, or
- the query is `.word` and the name begins with `word`, or `word(` and the name ends with `word`,
  or `.word(` and the name is `word`.

The best match scores each hit by where the whole query starts in the name (or a keyword, scaled
by 0.9) and how much longer the name is than the query; the highest score wins and a tie keeps the
first hit in group order. An empty query lists every entry and has no best match.

## `editor.api_reference_search { query, kind?, limit? }`

Searches without touching the panel. `kind` limits the search to one kind; `limit` caps the hits
returned (default 50, at most 1000). Read permission.

Result `{ query, kind, total, truncated, best, groups: [{ kind, count, entries: [{ id, kind, name,
summary, badges }] }] }`: `count` is the group's full size, `entries` the hits within `limit`,
`best` the best match's id, `summary` the first line of the entry's summary.

```json
{ "method": "editor.api_reference_search", "params": { "query": "spawn", "kind": "lua_function" } }
```

## `editor.api_reference_entry { id }`

One page. Read permission.

Result `{ id, kind, name, parent, signature, summary, details, keywords, badges, example, members }`.

## `editor.api_reference { open?, query?, kind?, page?, field? }`

The panel: `open` opens or closes it (the shell adds or removes the **API Reference** dock tab on
its next frame), `query` and `kind` set the search box and the kind filter (both open the panel;
`kind: null` clears the filter), `page` opens that entry's page (and the panel) and counts the find
text in it. `field: { component, path? }` opens the page of an Inspector field, as the field's
**API reference** context item does: `component` is a type path (`game::Door`) or a short type name
(`Door`), `path` a field path (`speed`, `translation.x`, `tint[2]`). The deepest documented field
the path names wins, else the type's own page; a `component` no listed type has is refused with
`api_entry_not_found` (`type:<component>`). `page` wins over `field` when both are given. Returns
the panel state:

`{ open, query, kind, page, entries, results, find }`, where `entries` is the index size, `results`
the panel's search as in `editor.api_reference_search` (at most 100 hits) and `find` the find bar.
`open` follows the dock: closing the tab with its X makes it `false`.

```json
{ "method": "editor.api_reference", "params": { "field": { "component": "Transform", "path": "translation.x" } } }
```

## `editor.api_reference_find { text?, previous? }`

The open page's find bar. A new `text` moves to its first match; the same text, or none, steps to
the next match, `previous: true` to the previous one; stepping wraps at both ends. Matches are
case-insensitive and do not overlap. The text is cut to 256 characters.

Result `{ text, count, current, label, range }`: `current` counts from 1 (0: none), `label` is
`hidden` (empty text), `no_match`, `matches` (a count, no current match: after the page changed)
or `match_of` (`current` of `count`), `range` the current match's byte range in the page text.

## `editor.api_reference_copy { id? }`

The Copy button on a page's example: puts the example of `id` (default: the open page) on the
clipboard on the panel's next frame and returns `{ id, text }`.

## Refusals

| Reason | Meaning |
|---|---|
| `api_entry_not_found` | `id` or `page` names no entry |
| `api_page_not_open` | `editor.api_reference_find`, or `editor.api_reference_copy` without `id`, with no page open |
| `api_no_example` | the entry has no example (a reflected type, field or variant) |
| `F0002` | a parameter of the wrong type, or a `kind` that is not one of the kinds above |

## The panel

The **API Reference** tab (panel id `api_reference`) is the same state drawn: a search box and a
**Kind** filter, the results grouped by kind with each group's count, and the open page with its
badges (**Deprecated**, **Experimental**), signature, summary, details, example and member links.
User guide: [API Reference](../user-guide/editor-guide/api-reference.md).

| Control | Action id | Agent equivalent |
|---|---|---|
| Help ▸ API reference, palette `help.api_reference` | `help.api_reference` | `editor.api_reference { open: true }` |
| Inspector field menu ▸ API reference | `inspector.api_reference` | `editor.api_reference { field }` |
| Search box, Kind filter | (text box, combo box) | `editor.api_reference { query, kind }` |
| A result, the parent link, a member link | `api_reference.open_entry` | `editor.api_reference { page }` |
| Back | `api_reference.back` | `editor.api_reference { page }` (the earlier page) |
| Find box, Previous match, Next match | `api_reference.find_previous`, `api_reference.find_next` | `editor.api_reference_find { text?, previous? }` |
| Copy example | `api_reference.copy` | `editor.api_reference_copy` |

The panel searches at most 2000 entries per frame (span `api_reference_panel`) and draws only the
visible result rows; while a search is still running the status line says how far it has got.
Back remembers the last 64 pages. A page lists its first 200 members.

Everything here is view state: nothing goes on the undo stack and no document changes.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.api_reference_copy
editor.api_reference_entry {"id": "<id>"}
editor.api_reference_find
```
