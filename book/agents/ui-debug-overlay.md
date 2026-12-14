# UI layout debug overlay (agents)

ADR-273 U02, ADR-1842, ADR-13273. Code: `regia_ui::debug_overlay`, `regia_ui::redraw_regions`.

The overlay draws extra quads on top of the UI, so a screenshot shows it. It needs no shader and costs nothing while it is
off. With `outlines` every laid-out node gets a one-pixel outline. For the `highlight` node the margin box is tinted
orange, the padding box green and the content box blue, and the border box is outlined in white. Margin, border and
padding come from the node's style when they are fixed lengths (auto counts as zero: it has no stored size; a percentage resolves against the parent's content width, as the layout does) and are scaled by the
UI scale the node was laid out at.

With `focus_graph` (ADR-2045) the overlay also draws the focus graph of the active scope: every focus candidate is
outlined in cyan, and from the focused node a connector (a horizontal then a vertical bar, with a square on the target)
runs to where each arrow press would go: up green, down orange, left magenta, right blue. Remembered group children are
not used, so the overlay shows the geometric graph. It draws under the master switch `enabled`.

With `redraw_regions` (ADR-13273) the overlay shows what the UI redraws. Extract caches each top-level subtree (a
child of a UI root) and walks it again only when something in it changed; every subtree walked is outlined in
magenta with a faint fill over its bounding rect, and the outline fades out over 12 frames. A subtree that keeps
changing stays lit, a steady UI draws nothing, and a full rebuild (a resize, a new image, the first frame) lights
every subtree. Only window UI is tracked, not camera-texture or world-space roots. It does not need the master switch
`enabled`, and switching it does not itself redraw the UI. A launched game turns it on with
`--debug-overlays=redraw_regions` (`book/agents/editor-launch.md`).

## Methods

- `ui.debug_overlay { enabled?, outlines?, highlight?, focus_graph?, redraw_regions? }` changes the overlay and
  requests a UI redraw (`redraw_regions` alone does not). With no parameters it reports. `highlight` is entity bits
  from `ui.query`; `null` clears it. Returns `{ enabled, outlines, highlight, boxes, focus_graph, focus,
  redraw_regions, redraw }` where `boxes` is `{ margin, border, padding, content }`, each `{ x, y, w, h }` in
  physical px, or `null` when nothing is highlighted, `focus` (with the focus graph on) is
  `{ focused, candidates, edges: [{ direction, entity }] }`, and `redraw` (with the redraw regions on) is
  `{ marked, shown: [{ x, y, w, h, age }] }`: `marked` counts the subtree redraws recorded since the overlay was
  created, `shown` lists the regions on screen now with their age in frames. Mutating; permission `edit_scene`.

```json
{"method": "ui.debug_overlay", "params": {"enabled": true, "outlines": true, "highlight": 4294967310}}
```

```json
{"method": "ui.debug_overlay", "params": {"redraw_regions": true}}
```

## Errors

| Code | Meaning |
|---|---|
| `bad_flag` | `enabled`, `outlines`, `focus_graph` or `redraw_regions` is not a boolean |
| `bad_entity` | `highlight` is not entity bits |
| `unknown_entity` | the highlighted entity does not exist |

`enabled`, `outlines`, `focus_graph` and `redraw_regions` are optional booleans. `highlight` is optional integer entity bits; `null`
clears it. `boxes` is `null` until the highlighted node has computed layout. The overlay's `enabled` master switch
must be true for either outlines or the focus graph to be drawn.

## Failure example

Captured CLI output from `regia agent call ui.debug_overlay '{"enabled":"yes"}'`:

```text
error: method call failed: `enabled` must be true or false (-32602): {"code":"bad_flag","hint":"pass a JSON boolean"}
```

## Workflow

Enable `outlines` and `focus_graph`, set `enabled` to true, and capture a screenshot to inspect layout and navigation.
Set `highlight` to a node id from `ui.query` to see its box model; pass `null` to clear the highlight, then disable the
overlay when done.

To find a UI that redraws more than it should, set `redraw_regions` to true, let the game run a few frames without
input, and read `redraw.shown` (or take a screenshot): on a steady screen it should be empty. A region that stays lit
names a subtree that changes every frame.
