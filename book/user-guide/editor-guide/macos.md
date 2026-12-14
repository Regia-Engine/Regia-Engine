# The editor on macOS

On a Mac the editor follows the Mac conventions (ADR-10152). Linux and Windows keep their keys; this page lists what
is different on macOS. Agents: [macOS editor conventions](../../agents/macos-editor.md).

## Keys

Cmd (⌘) is the primary modifier: every shortcut the editor lists as `Ctrl+…` on Linux and Windows is Cmd on a Mac,
and the command palette, tooltips and hints show it with the Mac symbols. Keymap files you export are the same on
every OS (they keep the `Ctrl+…` spelling), so a keymap made on Linux works on a Mac.

| Action | Linux and Windows | macOS |
|---|---|---|
| Undo | Ctrl+Z | ⌘Z |
| Redo | Ctrl+Shift+Z or Ctrl+Y | ⇧⌘Z or ⌘Y |
| Save level | Ctrl+S | ⌘S |
| Command palette | Ctrl+Shift+P | ⇧⌘P |
| Duplicate | Ctrl+D | ⌘D |
| Delete the selection | Delete | ⌫ (or Fn+⌫) |
| Toggle a viewport selection | Ctrl+click | ⌘click |
| Context menu | right click | right click or ⌃click (Control+click) |
| Compile game code | Ctrl+Alt+F11 | ⌥⌘F11 |
| Preferences | Edit ▸ Preferences… | ⌘, |
| Quit (asks about unsaved changes) | File ▸ Exit | ⌘Q |
| Close the window (floated window first, else asks about unsaved changes) | the window's close button | ⌘W |
| Hide the editor / hide other apps | | ⌘H / ⌥⌘H |
| Minimize | | ⌘M |

The modifier symbols are ⌘ Command, ⌥ Option, ⇧ Shift and ⌃ Control; ↩ is Return, ⎋ Escape and ⌫ Delete.

## Menu bar

The editor's menus are in the Mac menu bar at the top of the screen: the **Regia Engine** menu (About, Settings…,
Hide, Hide Others, Show All, Quit), then File, Create, Edit, View, Tools, Sequence, Play, Help and Window. Disabled
items are grayed out to match the editor's current state, and Dock Quit / logout route through the unsaved-changes
prompt. The same menus are still in the editor window. Items that need a file name or a confirmation (Open level…,
Clear caches…) open from the window's menus.

## Trackpad

| Gesture | Viewport |
|---|---|
| Two-finger scroll | pans the view |
| Pinch | zooms in and out |
| Two-finger twist | turns the perspective view about its target |
| ⌘ + two-finger scroll, or a mouse wheel | zooms |

The view stops as soon as the scroll's momentum ends. Pinch zooms toward the pointer when **Zoom to cursor** is on,
and two-finger pan and pinch also work in 2D curve, table, conversation, and timeline canvases. **Preferences ▸ Camera
▸ Trackpad scroll** changes what two-finger scrolling does: `auto` (pan on macOS), `pan`, or `zoom` (as on Linux by
default). Pinch and twist also work on Linux and Windows trackpads that send them.

## Retina and several displays

The editor draws at the display's full resolution on a Retina screen, and when you drag the window to a display with
another scale it re-lays out at the new scale on the next frame; the viewport renders at the pixels it covers.

## Files

File dialogs are the Mac's own open and save panels. File ▸ Recent lists the levels you opened, and files dragged from
the Finder onto the Content Browser import as on the other platforms.
