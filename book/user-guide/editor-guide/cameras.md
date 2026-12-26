# Cameras

<!-- index: Camera rig -->
<!-- index: Cameras panel -->

Panel id: `cameras`. The **Cameras** tab is the asset page for every `.camera.ron` in the project, the rig graph of the asset you select, and the camera drivers of a running game. Depth: [Camera framework](../../agents/camera-framework.md), [Gameplay panels](../../agents/editor-gameplay-panels.md).

The tab is in the default layout's bottom group. The Cinematics workspace opens it with shots and video. **View ▸ Reset layout** restores a closed tab. An agent opens it with `editor.layout_apply {"open": "cameras"}`. **Content ▸ New ▸ Camera rig** creates a file (`editor.create_asset` with `kind: "camera"`): one `look` slot and a rig named `follow`.

The page holds the edit world's assets. No driver runs there, so editing does not move a camera in a running game. **Save** writes the file; the asset watcher reloads it in the edit world and in the play world.

## Edit a rig

1. Open the tab. The first time it draws, it scans the project. Pick an asset. The **Asset** section lists status, issues, parameters, variables, input slots and the director.
2. Edit **Parameters**, **Rigs** (rename, duplicate, remove, add a node, tags, blend out) and **Transitions**. Each document change is one step on the editor's global history. **Undo** and **Redo** walk that shared history. A drag or a typing session in one field is one step until you let go.
3. Open **Rig graph**. Choose a rig and select a card or a Nodes list row for its typed form. Evaluation and issue badges report node state. Drag cards to arrange the view, or use the insertion sockets and parent/slot controls to move subtrees. The separate Transitions overview opens existing transition forms without changing node connections.
4. **Apply** validates the working copy and, with no errors, makes it the active version. **Save** (Ctrl+S while the pointer is over the panel) applies, writes the canonical file and marks the history saved. **Save\*** means unsaved edits.
5. Press Alt+P. The **Live** section lists drivers: the asset they name, whether they are bound, the primary rig, blend, layers and variables. Pick one to inspect it.

## Actions

| Action | Control | Agent method |
|---|---|---|
| Read assets, the page and drivers | The tab | `editor.camera_panel_get` |
| Select an asset or a driver | The lists | `editor.camera_panel_select` |
| Load one file, or scan | Opening the tab, or a path | `editor.camera_panel_load` |
| Read the displayed canvas | **Rig graph** | `editor.camera_canvas_get` |
| Edit tree or session layout | Canvas controls and typed forms | `editor.camera_canvas_edit` |
| Evaluate the working rig | Preview controls and local overrides | `editor.camera_canvas_preview` |
| Edit the working copy | The forms | `editor.camera_panel_edit` |
| Apply, save | **Apply**, **Save** | `editor.camera_panel_apply`, `editor.camera_panel_save` |
| Drive a running camera | **Live** | `editor.camera_panel_driver` |

## Keyboard

Tab moves between controls. The Nodes list supports keyboard selection and framing with Enter. Open the node palette with Tab or Space while the canvas has focus; Escape closes it. Named parent and insertion-slot controls provide structural editing by keyboard. Ctrl+S saves while the pointer is over the panel.

## Known limits

- A file that changes on disk replaces the working copy. Edits you have not saved are lost. **Apply** alone does not write the file.
- Saving uses the comment-preserving asset writer; comments attached to deleted fields move to the nearest remaining field.
- A `Hook` director cannot be fully checked in the edit world, which has no game code to ask. The play world checks the name.
- While play runs, a call that changes a driver is queued for the next frame. Read `last_call` on the next `editor.camera_panel_get`. Entity ids from the edit world and the play world are not the same; the selection clears when play starts or stops.
- `play_framework` stays false until the game adds `CameraPlugin`. A play session with no camera drivers says so.

## See also

[Play-in-editor](play-in-editor.md), [Sequencer](sequencer.md), [Editor guide](index.md).


The **Rig graph** tab uses the shared node canvas. Choose a rig, select a card
or a Nodes list row, and edit its typed settings. Drag a card to change its
session layout; move a subtree through its insertion socket or the named parent
path and insertion-slot controls to change evaluation order. Collapse hides a
container's descendants without removing them. Reset layout restores the
automatic arrangement.

**Preview** is a separate fixed-step camera evaluator. Reset captures the selected
scene target from its physics body pose when it has one, otherwise from its
transform, and copies solid colliders for preview collision. A collider is
captured on the entity that holds it, not by walking up to a parent body. Step advances
without changing the asset or scene. Run advances while the graph is visible.
A scene with neither a physics world nor a solid collider, or an unresolved
Hook, is reported explicitly. Live driver mode reads a running camera for this
asset. See [Camera rig canvas](../../agents/camera-rig-canvas.md) for automation.

Expand **Preview overrides** to set local parameter, variable, and input values.
These controls share the preview agent commands and leave asset defaults unchanged.
