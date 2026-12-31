# Viewport

Panel id: `viewport`.

The **Viewport** tab shows the level as the game renders it, from an editor camera you fly or
orbit, in one pane or four (perspective plus top, front and side). You select, move, rotate and
scale entities here, frame them, keep camera bookmarks, and during play possess the game camera.
Depth: [Viewport tools (agents)](../../agents/viewport-tools.md), [Viewports
(agents)](../../agents/viewports.md), [Independent viewports](../viewports.md),
[Gizmos](../gizmos.md).

The keys below act on the active pane (the one last clicked) while no text field has focus. A
user shortcut bound to the same command (Preferences ▸ Keymap) replaces the built-in key.

## Camera

| Action | Mouse / key | Agent method |
|---|---|---|
| Orbit | Alt+left-drag; right-drag orbits at half speed | none (a mouse gesture; `editor.focus` and `editor.bookmark` place the camera) |
| Pan | Middle-drag (right- or middle-drag in an orthographic pane) | none |
| Zoom | Scroll, or Alt+right-drag | none |
| Fly | Hold the right button and press W / S / A / D (forward, back, left, right), E / Q (up, down); right button + scroll changes the fly speed | none (a held-key gesture) |
| Frame the selection | F (also **View ▸ Frame selection (F)**) | `editor.focus` |
| Store a camera bookmark | Ctrl+0 … Ctrl+9 | `editor.bookmark` |
| Recall a bookmark | 0 … 9 | `editor.bookmark` |

## Selection and gizmos

| Action | Mouse / key | Agent method |
|---|---|---|
| Select | Click an entity; Shift+click adds, Ctrl+click toggles | `editor.select`, `editor.pick` |
| Box select | Left-drag on empty space; Shift adds, Ctrl+Shift removes, Ctrl toggles | `editor.box_select` |
| Box select mode | **Preferences ▸ Viewport ▸ Box select mode**: touching (default), enclosed, or by direction (a drag to the right encloses, to the left touches); **Box select includes hidden-behind objects** also takes what is behind others ([Box select modes](../../agents/box-select-modes.md)) | `editor.prefs_set` (`viewport.box_select_mode`, `viewport.box_select_occluded`) |
| Box select with the keyboard | **Edit ▸ Select ▸ Box select with the keyboard**: arrows move, Space anchors, arrows extend, Enter selects (same modifiers as the box), Escape cancels | `editor.keyboard_box`, `editor.box_select` |
| Invert selection | **Edit ▸ Select ▸ Invert selection** (palette: `selection.invert`); hidden and locked entities stay out | `editor.select_invert` |
| Select descendants | **Edit ▸ Select ▸ Select descendants** (palette: `selection.descendants`) | `editor.select_descendants` |
| Lasso select | Hold L while left-dragging (or run **Lasso select** from the palette to make every drag a lasso); same modifiers as the box | `editor.lasso_select` |
| Select similar | **Edit ▸ Select ▸ All of the same kind / with the same components / using the same asset / in the same layer**, or the Outliner row menu's **Select similar** | `editor.select_similar` |
| Grow select | Toolbar ▸ **Grow select**, then click a terrain cell, an instance, a grid block or a splat: the selection grows over connected neighbors until a rule in the window stops it. Drag to move, rotate or scale the group; Escape cancels ([Grow region select](../../agents/grow-region-select.md)) | `editor.select_grow`, `editor.grow_transform` |
| Pick from overlapping objects | Alt+click lists everything under the cursor, nearest first; Up / Down / Enter pick, Escape closes (palette: **List the objects under the cursor**) | `editor.pick_stack` |
| Select a group by clicking a part | Outliner row menu ▸ **Selection root**; Ctrl+click still picks the part | `editor.selection_root` |
| Hover highlight | Rest the pointer on an entity: a thin outline shows what a click selects | none (pointer only) |
| Place an asset | Drag it from the Content Browser: a wire box shows where it lands; release places it, Escape cancels | `editor.drop_preview` |
| Measure | M, then drag for a distance, click again for the angle; hold V to snap to vertices; Escape leaves | `editor.measure` |
| Move gizmo | W | `editor.set_gizmo {"mode":"translate"}` |
| Rotate gizmo | E | `editor.set_gizmo {"mode":"rotate"}` |
| Scale gizmo | R | `editor.set_gizmo {"mode":"scale"}` |
| Move, rotate and scale together | Viewport toolbar **Tools ▸ Transform tool ▸ Move, rotate and scale**, or the palette command **Combined move, rotate and scale tool** (no default key; bind it in the keymap) | `editor.set_tool {"tool":"combined"}` |
| Cycle transform tool | Space | `editor.set_tool {"cycle":true}` |
| Drag a marked vector field | Select the entity, then drag the point at the end of a guide line from the entity: a target, offset or spawn point field | `editor.vector_handle_drag` |
| Keyboard move / rotate / scale | Shift+W / Shift+E / Shift+R (Enter or click confirms, Esc cancels) | `editor.modal_transform` |
| Show or hide pane transform gizmo | Palette: **Show or hide the transform gizmo in the active pane** (click the **Gizmo hidden** badge to show) | `editor.set_viewport {"gizmo_hidden":true}`, `editor.viewport_badges {"show_gizmo":true}` |
| Snap while dragging | Hold Ctrl | `editor.set_gizmo {"snap":true}` |
| Snap to a vertex | Hold V while dragging | `editor.vertex_snap` |
| Drop the selection to the floor | End | `editor.drop_to_floor` |
| Collider handles | C (bare C; Ctrl+C belongs to copy), or **Tools ▸ Collider handles (C)** | `editor.collider_handles` (reads or sets the tool), `editor.collider_handle_drag` |
| Align new placements to the surface | **Tools ▸ Align to surface** | `editor.placement_options` |
| Move an entity exactly | the gizmo, or type in the Inspector | `editor.set_transform` |

### During a transform drag

Grab a move, rotate, or scale handle. Press **X**, **Y**, or **Z** to constrain the drag to that
axis. Hold **Shift** with the key to use the plane perpendicular to it. Repeat the same chord to
switch between world and local axes. The lines through the starting pivot show the active axes.

Type a number for an exact distance in meters, angle in degrees, or positive scale factor.
**Backspace** edits the number. Press **Enter** or release the primary button to commit one undo
step. **Escape** or the secondary mouse button restores the starting poses. Cancel also removes
copies created by **Alt**-drag. [Transform drag sessions (agents)](../../agents/gizmo-drag-session.md)

While a move drag runs you can also type coordinates: `1,2,3` places the selection at that
absolute position, `@1,2,3` moves it by that offset from where the drag started, and `5@45` moves
it 5 meters at 45 degrees in the view plane. `90deg` or `3cm` add a unit, and `<45` turns by 45
degrees during a rotate drag. **Tab** cycles the fields of a multi-field entry. Snap and axis
constraints still apply to the changed components.

While you drag, a label beside the gizmo shows the step so far: the distance moved, the angle
turned, or the scale factor. Distances use the project's length unit. A step that snapping set ends
in **(snapped)**. Game view hides the label with the rest of the gizmo. To change the unit, set
`length_unit` in the `[editor]` table of `Regia.toml` to `mm`, `cm`, `m`, `km`, `in`, `ft`, `yd`,
or `mi` (the default is `m`). Typed numbers stay in meters.

During an **Alt**-drag, release **Alt** and press it again to leave a copy where the dragged copy is
now. Keep dragging and tap again to lay down a row. Release the mouse button to keep the last copy;
the whole row is one undo step, and **Escape** removes every copy.

## Toolbar and overlays

| Action | Control / key | Agent method |
|---|---|---|
| Four views | **4 views** | `editor.set_viewport` (layout) |
| Game view (hide editor overlays) | **Game view (G)**, G | `editor.set_viewport` (`game_view`) |
| Render quality of the pane | **Quality: …** | `editor.set_viewport` (quality) |
| Show grid, icons, bounds, outline, proxies, audio ranges, stats | **Show** menu; **View ▸ Grid**, **Selection labels**, **Realtime viewport** | `editor.set_viewport` (show flags), palette commands `view.toggle_grid`, `view.toggle_labels`, `view.toggle_realtime`, `view.toggle_audio_gizmos` |
| Draw the baked navigation mesh | **Show ▸ Navigation** | `editor.set_viewport` (`navigation`) ([Create menu and helpers](../../agents/create-menu.md)) |
| Place a player start, trigger volume, light, camera, audio emitter, decal, post-process volume, spline, nav link or smart object at the focus point | **Create ▸ Player start**, **Trigger volume**, **Point light**, **Spot light**, **Directional light**, **Camera**, **Reflection capture**, **Audio emitter**, **Rect light**, **Tube light**, **Decal**, **Post-process volume**, **Spline**, **Nav link**, **Smart object** (and **Create ▸ Shape**) | `editor.create_entity` ([Create menu and helpers](../../agents/create-menu.md)) |
| Possess the game camera during play | **Possess (F8)**, F8 | `editor.set_viewport` (`possessed`) |
| Debug views and overlays | none in the toolbar | `editor.set_render_override`, `editor.set_scalar_overlay` |
| Look at a capture | none | `editor.capture_viewport`, `editor.viewport_stats` |

The **Icons** flag also draws a player start's flag and a facing arrow on the floor, and every
trigger volume (a sensor collider) as a dashed pink outline (the **Colliders** overlay draws
sensors solid instead).

## Terrain and 2D modes

With the terrain tool on, the viewport paints the heightfield:

| Action | Key | Agent method |
|---|---|---|
| Terrain tool on or off | T (pointer over the viewport) | `terrain.stroke` paints without the tool |
| Brush size smaller / larger | `[` / `]` | `terrain.stroke` `radius` |
| Strength down / up | `-` / `=` | `terrain.stroke` `strength` |
| Brush mode | 0 … 9 | `terrain.stroke` `mode` |
| Previous / next paint layer | `,` / `.` | `terrain.stroke` `layer` |
| Stroke; inverted stroke | left-drag; Shift+left-drag | `terrain.stroke`, `editor.terrain_scatter_brush` |

2D mode ([2D](../2d.md), [Editor 2D mode](../../agents/editor-2d.md)): B turns it on and off;
`,` / `.` step the tile layer and `[` / `]` the terrain set; Shift erases while painting. Agent
methods `editor.mode2d_set`, `editor.mode2d_get`, `editor.tile_stroke`, `editor.tile_stamp`,
`editor.tilemap_save`.

## Keyboard and accessibility notes

The viewport takes keyboard focus. To select and transform without a pointer, use the
[Outliner](outliner.md) and [Inspector](inspector.md), and press F to frame the selection.
The constraint and numeric keys act during a handle drag. Box select works from the keyboard through
**Edit ▸ Select ▸ Box select with the keyboard**; while it runs the pane's screen-reader name lists
its keys. Findings and follow-ups are in
[Editor accessibility](accessibility.md).
