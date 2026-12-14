# Editing curves and undoing key changes

The Clip panel, Sequence Curves, and Inspector fields share a curve widget. Select a key on
the canvas or press Enter on a key row. Open **Key options** with the keyboard to choose an
interpolation mode or delete the key. **Zoom to fit** is available in the same menu. The
Sequence Curves menu also exposes the tangent mode.

Drag a key to move it in time and value. Drag a tangent handle to change the slope and hold
Alt to edit one side. A drag makes one undo entry, even when a key passes a neighbor. The key
list supports Left and Right for time changes and Delete for removal. Ctrl+Shift+A
(Command+Shift+A on macOS) adds a key after the focused row. Alt+Up and Alt+Down
change a key's value in the Clip panel and Inspector, or its tangent slope in Sequence Curves.

Use the existing agent method for the document you are editing.

| Document | Agent method |
|---|---|
| Clip curve or property track | [`editor.anim_clip` with `op: "set_curve"`](animation-editor.md#clips-and-skeletons) |
| Float or vector component in a sequence | [`editor.seq_curve_state` and `editor.seq_curve_edit`](seq-curve-panel.md#agent-methods) |
| Reflected curve field | [`editor.curve_field_edit`](inspector.md#editorcurve_field_edit) |

Use `editor.undo` to undo the edit and `editor.redo` to replay it. Clip and sequence curve
visibility and locks are available through [`editor.curve_view`](animation-editor.md#live-parameters-the-recorder-and-the-clip-preview).
