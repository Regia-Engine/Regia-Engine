# Editor chrome: Outliner, Inspector and dialogs (agents)

ADR-16181 (on ADR-16115). Code: `regia_editor::tree_rows`, `regia_editor::section_chrome`,
`regia_editor::dialog_chrome`, `regia_editor::agent_parity::action_button_styled`.

This page describes what the restyled Outliner, Inspector and dialogs look like to an agent. Nothing here adds an
agent method or error code: every restyled widget keeps its accessible name, so `editor.a11y_tree`, `editor.a11y_action`
and screenshots reach them as before.

## Outliner

- A row is one full-width band: a light wash while hovered, the selection fill while selected. Labels draw no
  frame of their own.
- The disclosure chevron, the visibility toggle (eye, eye off) and the lock toggle (lock, unlock) are line icons
  in the muted color. Their accessible names are unchanged.
- Indent guides mark each ancestor level under its chevron.
- A prefab instance shows a link icon named `Prefab instance`; a folder shows the folder icon.
- The search field has a search icon in its left margin.
- An empty level shows a scene icon beside `(empty level — create an entity)` and the quick-create buttons
  (Secondary buttons, named by their kind).

## Inspector

- A component header shows a band, a chevron icon and a component icon. The header's name is the component's short
  name; the icon is drawn in reserved space and is not part of the name.
- Field labels sit in a column at least a third of the pane wide (between the interaction width and 140 points), so
  labels of different components line up.
- Number fields use the monospace face and show a 1 px scrub track along the bottom edge, in the signal color while
  hovered or dragged. In vector rows the x, y and z lanes have a 3 pt tag on the left edge in the gizmo's axis
  colors (w is muted).
- Add component is a Primary button with a plus icon.

## Dialogs

New level, Save all, About, Clear caches, Delete with references, Delete unused content and Restore window session
open in one window look: at least 320 points wide, not collapsible, inside the theme's window margin. Their buttons
sit in a footer row below the body: the main action is Primary (signal fill), destructive confirms are Danger, the
rest are Secondary. Button names are their text, as before.

## Captures

`tests/editor_chrome_screens.rs` writes PNG captures of the Outliner with the Inspector, About, New level, Save all
and Preferences in Piercing Graphite and Paper at 100 % and 150 %:

```sh
REGIA_EDITOR_SHOTS=/path/to/shots cargo test -p regia_editor --test editor_chrome_screens
```

Files are named `chrome_<scene>_<theme>_<percent>.png`. Without `REGIA_EDITOR_SHOTS` they go to the temp
folder. Run it on the base commit and on the change to compare before and after.
