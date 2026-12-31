# Dialog stack, narrow dock and find in sections (agents)

The editor keeps its dialogs in a stack, folds its docked columns into one tab strip when the main
window is narrow, opens closed Outliner sections while a search is set, and offers Retry on a
failed preview (`docs/specs/19-editor.md`, "Dialog stack, narrow dock and find in sections";
ADR-16010). Each behavior has a read method an agent can check after driving the UI.

## Dialog stack: `editor.dialogs`

Dialogs answer from the top down. The newest open dialog is the top: Enter and Escape go to it
alone, it draws over a translucent veil, and a click under the veil (on a lower dialog, a toast or
a panel) does nothing. Toasts draw under dialogs while one is open. When the top dialog's text
field, or a field in a popup it opened, has focus, the first Escape leaves the field and the second
answers the dialog.

```json
{"method": "editor.dialogs", "params": {}}
```

Result: `{ dialogs, open: [{ key, title, top }], top, veil }`. `dialogs` holds what each extension
box or form asks ([Editor extensions](editor-extensions.md)). `open` is in opening order; `top` is the key
of the dialog keys go to (`null` when none is open); `veil` is true while a dialog is open. A dialog
opened this frame becomes the top on the next frame, so wait one frame
(`wait_until`) before expecting it as `top`. Save all reports the key `save_all`; extension UI-kit
dialogs report their own ids. Dialogs not yet on the stack (missing references, crash recovery,
delete references, rename many, project upgrade) are not listed.

## Narrow dock: `editor.dock_narrow`

Below 560 points of dock width the docked columns of the main window draw as one tab group holding
every main tab; at 600 points or wider the columns come back. The saved layout and
`editor.layout_get` keep the columns throughout. A panel opened or brought forward while narrow
shows in the strip, and the tab the strip shows stays shown in its column afterwards. Closing or
opening a tab in the strip carries over to the columns; splitting is off while narrow. Floating
windows are untouched.

```json
{"method": "editor.dock_narrow", "params": {}}
```

Result: `{ narrow, width, collapse_below, restore_at, groups, tabs, active }`: `groups` is the tab
groups drawn on the last frame (1 while narrow), `tabs` the main panel ids in layout order and
`active` the shown one. Read it after the window has drawn at least one frame at its new size.

## Find in sections: `editor.outliner_find`

While the Outliner search is set, closed category sections (Group by category) and closed level
groups list their matches, and a new search text scrolls its first match into view once. Clearing
the search gives the closed sections back.

```json
{"method": "editor.outliner_find", "params": {"query": "lamp"}}
```

Result: `{ query, matches, first, first_index, listed, filter_error }`: the count of entities the
search matches, the first matching entity id and its row index, the rows listed, and why the query
does not parse (`null` when it does). The next Outliner drawn shows the query in its search box.
An empty `query` clears the search. Read the rows with `editor.outliner_rows`.

## Preview Retry

A preview whose render failed shows its error with a Retry button beside it; Retry renders the
preview again. The Material Graph preview uses it; a graph with errors still asks for a fix first.
