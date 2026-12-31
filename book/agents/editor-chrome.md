# Editor window chrome (agents)

ADR-16180. Code: `regia_editor::toolbar_chrome`, `regia_editor::dock_chrome`, `regia_editor::chip`,
`regia_editor::status_chrome`. The type, icons and button kinds come from
[Editor line icons (agents)](editor-icons.md) and [Design tokens and contrast gate (agents)](design-tokens.md).

This page describes how the main editor window's toolbar, dock tabs, Output Log, Content Browser toolbar and status
bar look, and what an agent or test finds in the accessibility tree. No agent method changed: every restyled button
keeps its previous accessible name, so `editor.a11y_tree`, `editor.a11y_action` and kittest lookups by label match as
before.

## Main toolbar

The toolbar row has three parts:

- **Transform cluster** at the start: the Select, Move, Rotate and Scale tools (the gizmo mode), a world/local space
  toggle and a snapping toggle. Each is an icon button with a tooltip. The tools are named `<Tool> tool` (for
  example `Move tool`). The space toggle is named `Transform space: World space` or `Transform space: Local space`,
  and snapping is named `Snapping`. The tools and snapping report their on/off state to screen readers; the space
  button's name says the current space. Ctrl inverts snapping while held.
- **Play cluster**, centered in the row: Play and Simulate (icon and label), then Pause or Resume, Stop and Step
  (icon only, the label in the tooltip). The accessible names are the action labels (`▶ Play`, `⏸ Pause`,
  `⏹ Stop`, `⏭ Step`). Step is always shown and is enabled only while the session is paused, so the cluster keeps
  its width when the play state changes.
- **Status and secondary actions** after the play cluster, then the workspace switcher at the end. The secondary
  actions have two parts. The head is the start option, speed and mute, the play target, the network view switch and
  the preview language. The tail is Play in window with its resolution and device menus, Quick settings, Keep changes
  and extension actions. When the row is too narrow, the tail moves first into an icon menu named
  `More play options`. If the row is still too narrow, the head moves into that menu too. Controls inside the closed
  menu are not in the accessibility tree, so an agent that cannot find a play-toolbar control by name should open
  `More play options` first, or use the control's agent method. When centering the play cluster would overlap the
  transform cluster, the play cluster follows it instead.

All toolbar controls are the same height: the theme's compact target (24 pt in the brand themes). Related buttons
sit in an outlined cluster with the line color.

## Dock tabs

- The tab strip uses the theme's well color. The active tab uses the panel body color, so it joins the panel below
  it, and has a 2 pt Signal strip along its top edge. Inactive tabs are flush with the strip. Hovered tabs use the
  hover colors.
- Close buttons are drawn in the muted color and brighten on hover. They stay visible on every closeable tab, so tab
  widths do not change as the pointer moves.
- Splitters between panels are drawn in the line color and turn Signal when hovered or dragged.
- Every tab text color has at least 4.5:1 contrast against its fill in every built-in theme; a unit test checks all
  six.

## Panel titles

The Content Browser and the Output Log start their header row with a line icon in the muted color and the panel
title (`toolbar_chrome::panel_title`).

## Output Log

- The level filter is a row of chips (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`), each with its level icon. A chip is
  lit for the chosen level and every more severe one. Clicking a chip shows that level and everything more severe.
  The chips are selectable widgets named by their level, and their state is reported to screen readers.
- Each row has a level icon in the level color, then the level, the target and the message in JetBrains Mono. The
  target is in the muted color. The expanded detail row uses the same layout.

## Content Browser

- The List and Grid toggle is a pair of icon buttons named `List` and `Grid`, which report their state.
- In the breadcrumb, back and forward are arrow icons, the subfolder menu is a chevron, folder names are in
  JetBrains Mono (they are paths), and the favorite toggle is a star icon. Their accessible names are unchanged.
- Rescan is a refresh icon named `Rescan the assets folder`. The collection form's create and cancel buttons are
  plus and close icons.

## Status bar

The trailing side of the status bar shows three meters: `FPS`, `Frame` (the mean time between editor frames) and
`Memory` (the editor process's resident memory). Labels are in the muted Geist face and values in JetBrains Mono.
Values are averaged over one second, and memory is read once a second. The units (`ms`, `MB`, `GB`) come from the
editor catalog, so they follow the UI language within one second of a switch. Each meter is two text labels in the
accessibility tree (`editor.a11y_tree`), the value then its name, with the meter's description as hover text.
An idle editor repaints only on input, so the
FPS meter reads low while nothing changes. Pixel tests that capture the status bar must not compare its trailing
side, because the values change between runs.

## Captures

`crates/regia_editor/tests/editor_chrome_screens.rs` renders the main window with a small project open through the
editor's offscreen window capture. It covers the Content Browser view, the Output Log view and a narrow window, in
Piercing Graphite and Paper, at 100 % and 150 % UI scale. Set `REGIA_EDITOR_SHOTS` to a folder to keep the PNGs
(`chrome_<view>_<theme>_<percent>.png`). The test checks that each capture is painted in the theme's surface and text
colors. It compares no golden, so a person reviews the captures.
