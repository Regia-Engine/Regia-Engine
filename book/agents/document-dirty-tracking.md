# Document dirty tracking

Dirty state belongs to each open document. Read it from the document list; a level history's
aggregate dirty bit or the active tab's bit does not describe every open asset.
SP-13's regression checks use the existing material graph editor surface (ADR-11280).

For levels and layer files, `editor.levels_open` lists each document's `id`, `file` and `dirty`.
Save one with `op: "save"` and its `document` id; see [Levels and layers](levels-layers.md).
The shared undo history remembers each document's save point. Sequences likewise compare
each opened player's sequence with its saved copy; see [Sequences](sequence-player.md).

For the material graph panel, `editor.matgraph_tabs` lists separate `dirty` values for graphs,
functions and instances. `editor.matgraph_state` describes the active document.
`editor.matgraph_save` saves the active document. Selecting another tab preserves the other
open documents and their saved copies. See [Material graph editor](material-graph-editor.md#tabs).

To check two documents in that panel:

1. Open and save A with `editor.matgraph_open` and `editor.matgraph_save`.
2. Open and save B with `editor.matgraph_function_open` and `editor.matgraph_save`.
   The function opens in another tab and preserves A. `editor.matgraph_open` replaces its active tab.
3. Select A with `editor.matgraph_tabs { select: 0 }`, then add a node with `editor.matgraph_edit`.
   The tab list must report A dirty and B clean.
4. Select B and add a node. Both tabs must report dirty.
5. Select A and save it. A must report clean and B dirty; B's saved file stays unchanged.

`editor.undo` and `editor.redo` follow the document where the edit happened, even while another
tab is active. Returning to a saved document's content makes that document clean.
The tests `two_documents_dirty_independently` and `panel_flag_does_not_collapse_documents`
in `crates/regia_editor/tests/document_dirty_tracking.rs` exercise the registered extension.
The panel test uses two graphs of the same kind, so each needs its own flag. The checks run
without a GPU, window, wall-clock synchronization or golden images. The companion
`shared_level_history_keeps_document_save_points_independent` edits two open levels through
the Inspector command path, reads and saves their document flags over the same extension,
and checks that undoing B after saving A leaves both clean; redoing B dirties B again.

This recipe uses existing methods and error codes; no protocol additions are needed. Dirty
flags are editor session state, so no saved format or wire version changes. A panel that opens
one document at a time still has its existing open/replace behavior.
