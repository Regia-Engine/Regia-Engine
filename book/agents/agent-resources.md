# Open documents and view scroll

An agent can list the documents that are open in the editor, read one with its unsaved edits, and
scroll a panel without touching what the person has selected (ADR-16904).

| Method | Does |
|---|---|
| `editor.documents` | Lists the open levels and asset documents |
| `editor.document_read` | Returns one document as text |
| `editor.scroll_view` | Scrolls a panel to a position, or tells where it is |

All three need only the `read` permission and change no document.

## `editor.documents`

No parameters. Returns `{ count, documents: [{ id, kind, label, path, dirty }] }`: the loaded levels first,
then the documents of the asset editors.

```json
{"method": "editor.documents", "params": {}}
```

| Field | Holds |
|---|---|
| `id` | `d1`, `d2` and so on. Pass it to `editor.document_read` |
| `kind` | `level`, or the kind of the asset editor |
| `label` | The name the editor shows |
| `path` | The file, from the project folder; `null` for a document that was never saved |
| `dirty` | `true` when it has unsaved edits |

An id belongs to one document until the editor closes. It is not given to another document after the first
one is closed, and a document that is opened again has its old id. A tab keeps its id when it is saved to
another file. A document without a tab of its own is known by its path, so a new path gives it a new id.
Ids start again when the editor starts again.

While a prefab is edited, the list has the prefab and the level that was set aside for it. A level variant
with unsaved edits can be read only while it is the main level.

## `editor.document_read`

Params: `id` (from `editor.documents`).

```json
{"method": "editor.document_read", "params": {"id": "d1"}}
```

Returns `{ id, kind, path, dirty, source, bytes, text }`. `text` is what a save would write now, with the
unsaved edits, and nothing is saved by reading it. `source` is `editor` when the text comes from the open
document and `file` when it is the text of the saved file.

| `error_code` | Meaning |
|---|---|
| `open_document_unknown` | No open document has this id. List the documents again |
| `open_document_unreadable` | The document cannot be written as it stands, for example an animation graph that does not compile, or its file cannot be read |
| `open_document_too_large` | The text is over 16 MiB |

## MCP resources

`regia mcp` lists every open document in `resources/list` next to the fixed resources, with the URI
`regia://documents/{id}`. `resources/read` of that URI returns the `text` above.

<!-- not-a-request -->
```json
{"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": {"uri": "regia://documents/d1"}}
```

The server sends no notification when a document opens or closes: list again to see the change. When no
editor is attached, or it does not have `editor.documents`, the list has the fixed resources only.

## `editor.scroll_view`

Params: `view`, `instance` (which one, when the panel is open more than once; default 0), `x` and `y`
(points from the left and from the top; an absent axis stays where it is).

| `view` | Scrolls |
|---|---|
| `outliner` | The rows of the Outliner |
| `content` | The rows or tiles of the Content Browser |
| `sequence_timeline` | The tracks (`y`) and the time (`x`) of the sequence timeline |

```json
{"method": "editor.scroll_view", "params": {"view": "outliner", "y": 480}}
```

Returns `{ view, instance, x, y, max_x, max_y, queued }`. The panel moves when it draws its next frame, so
`queued` is `true` after a request and `x` and `y` are where it will be. A position past the end stops at
`max_x` or `max_y`. Without `x` and `y` the call only tells where the view is.

The selection stays as it is. To select an item and bring it into view, use `editor.select`. To scroll a
list of the game's own UI, use `ui.scroll_to` ([UI lists](ui-list.md)).

`scroll_view_not_drawn` means the panel is closed or behind another tab, so it has no position yet.

## Reads that are bounded

- `editor.seq_timeline_state` takes `from` and `to` in seconds and returns only that window
  ([Sequence Curves panel](seq-curve-panel.md)).
- `editor.hierarchy` returns 16 levels unless `max_depth` says otherwise, and marks the nodes it cut
  ([Outliner hierarchy edits](hierarchy.md)).
- A request that opens more than 127 arrays and objects at once is refused with `json_too_deep` before it
  is parsed ([Protocol](protocol.md)).

## What an agent sees after a change of access

When a tool grant is added, removed or changed, `editor.recent_projects` stops giving the date, engine
version and thumbnail of the projects opened up to then ([Project browser](project-browser.md)).
