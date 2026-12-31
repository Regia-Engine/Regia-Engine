# Outliner

Panel id: `outliner`.

The **Outliner** tab (docked left) is the level's entity tree: every entity by name, children
under their parents. Search it, select from it, rename, reparent by dragging, group, duplicate
and delete. A multi-entity edit is one undo step. Depth: [Editor hierarchy drag and
drop](../../agents/editor-hierarchy.md), [Hierarchy](../../agents/hierarchy.md), [Entity
kinds](../entity-kinds.md).

Delete, Ctrl+D and Ctrl+G act while the pointer is over the Outliner and no text field has
focus; a user shortcut for `outliner.delete`, `outliner.duplicate` or `outliner.group`
(Preferences ▸ Keymap) replaces the built-in key.

| Action | Control / key | Agent method |
|---|---|---|
| Select | Click a row; Ctrl+click toggles, Shift+click selects a range, Ctrl+Shift+click adds a range | `editor.select`, `editor.get_selection` |
| Select everything | **Select all** | `editor.select` |
| Search | The search field (`kind:<name>`, `kind:none`, `kind:?` filter by kind) | `editor.hierarchy` |
| Group rows by category | **Group by category** | `editor.hierarchy` |
| Rename | Right-click ▸ **Rename…** | `editor.set_property` (the `Name` component) |
| New child | Right-click ▸ **Create empty child** | `editor.spawn` with `parent` |
| Duplicate | Right-click ▸ **Duplicate**, Ctrl+D | `editor.duplicate` |
| Group | Right-click ▸ **Group**, Ctrl+G | `editor.group` |
| Make a prefab of the selection | Right-click ▸ **Create prefab from selection…**, type the file (under `assets/`, ending in `.prefab.ron`), **Create prefab** | `editor.create_prefab` ([Create prefab from selection](../../agents/prefab-create.md)) |
| Reparent | Drag a row onto another row, or onto **Move to root**; hold Alt to drop without keeping the world transform | `editor.reparent` |
| Unparent | Right-click ▸ **Unparent** | `editor.reparent` with a null parent |
| Select a subtree or the children | Right-click ▸ **Select subtree**, **Select children** | `editor.select_hierarchy` |
| Delete | Right-click ▸ **Delete**, Delete | `editor.delete` |
| Undo, redo | Ctrl+Z, Ctrl+Shift+Z / Ctrl+Y | `editor.undo`, `editor.redo` |
| Paste next to an entity | Right-click ▸ **Paste as sibling**, or Edit ▸ **Paste as sibling** | `editor.paste` with `sibling_of` ([Outliner tree](../../agents/outliner.md)) |
| Swap entities for the copied ones | Right-click ▸ **Paste replacing**, or Edit ▸ **Paste replacing selection**; each copy keeps the replaced entity's parent and transform | `editor.paste` with `replace` |
| Give entities the look, physics or other settings of one entity | Select the source, Edit ▸ **Copy attributes**; select the targets, Edit ▸ **Paste attributes** and choose the categories | `editor.copy_attributes`, `editor.paste_attributes` ([Command safety](../../agents/command-safety.md)) |
| Copy a reference for a script or agent | Right-click ▸ **Copy reference (guid)** or **Copy reference (path)**; an entity field's **Paste reference** button in the [Inspector](inspector.md) then sets it | `editor.entity_reference_copy`, `editor.entity_reference_paste` |

The row's ▾ / ▸ button folds a subtree. With the selection made here, the
[Viewport](viewport.md)'s F frames it and the [Inspector](inspector.md) edits it, so the whole
select-and-edit loop works from the keyboard. Findings: [Editor accessibility](accessibility.md).

## Use a Content Browser asset on a row

Drag an asset from the Content Browser onto an entity row. A prefab, mesh, or sound becomes a
child at the row's local origin. A material, texture, or other compatible asset fills an existing
property. If multiple properties match, choose one from the menu. Dimmed rows cannot use the
asset. The row shows the reason on hover and the panel shows it after a refused release.

From the keyboard, select one asset in the Content Browser, select the destination Outliner
row, then press Shift+F10 and choose **Use selected asset**. Use the arrow keys or Tab to reach a
field and Enter to choose it. Escape cancels. An applied drop is one undo step.

## Change the order of siblings

In the Outliner's **Columns** menu, choose **Sort by hierarchy order**, and clear the search.
Drag a row to the top or bottom edge of another row: a line shows where it lands, and the drop
puts it there among that row's siblings, moving it under that parent if needed. Dropping on the
middle of a row still makes it a child of that row. From the keyboard, select rows and press
Alt+Up or Alt+Down, or choose **Move up** or **Move down** from the row menu (Shift+F10). Each
change is one undo step. The order is saved with the level, and UI layout and 2D sprites at the
same depth follow it.

While you drag an entity or an asset, hold it over a closed row or folder for a moment to open it.
If you move on without dropping inside it, the row closes again.

## Folders and keyboard menus

Folders organize top-level entities without adding entities to the level. Empty folders are saved
with the level and reopen in the Outliner; creation-order sort also survives save and reload.
Tab reaches both a folder row's expand/collapse arrow and its label, Enter opens or closes it,
Shift+F10 opens its context menu from either control, F2 renames it, and Delete removes the folder
while keeping its entities.

## Pin rows to the top

Choose **Pin to top** from any entity row's context menu (right-click or Shift+F10) to keep that
row at the top of the Outliner regardless of the active sort order or search filter. Click (or
Tab to and press Enter on) the pin button on a pinned row to unpin it, or choose **Unpin all rows**
from the **Columns** menu. Pins are saved per user in `.regia/outliner_view.ron` and never touch
the level file or the undo stack.
