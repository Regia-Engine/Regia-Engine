# `editor_layout.ron` and named layouts (dock layout, v5)

Spec: `docs/specs/19-editor.md` § 2 (Layout), ADR-2321, ADR-7753. One shape for three places: the user default `<user config>/regia/editor_layout.ron`, the project's `.regia/editor_layout.ron`, and the named layouts `<user config>/regia/layouts/<name>.editor_layout.ron` (`<name>.workspace.editor_layout.ron` for a workspace). Registered in `cargo xtask check-formats` and `regia upgrade-project` as `editor-layout` (ADR-7902; the shape is guarded through `regia_core::editor_formats`, kept equal to the editor's types by `regia_editor`'s `user_formats` tests). Fuzz target `editor.layout` (`regia_editor::baseline_fuzz`); corpus fixture `crates/regia_agent/tests/fixtures/format-corpus/editor-layout/` (loaded by `crates/regia_editor/tests/format_corpus.rs`).

```ron
(
    format_version: 5,                          // 1 through 5
    root: Split(                                // Tabs(tabs, active) or Split(axis, fraction, first, second)
        axis: Horizontal,                       // Horizontal | Vertical
        fraction: 0.2,
        first: Tabs(tabs: ["outliner"], active: 0),
        second: Tabs(tabs: ["viewport", "content", "utility:starter/rename_with_prefix"], active: 0),  // v4 utility tab
    ),
    known_panels: ["viewport", "outliner", "content", "problems"],  // optional
    floating: [                                 // optional (v2); floating windows
        (tabs: ["problems", "content#1"], active: 0, rect: Some((40.0, 60.0, 480.0, 320.0))),
    ],
    instances: {                                // optional (v3); each panel instance's own state by tab id
        "outliner": (filter: "kind:light"),
        "outliner#1": (filter: "tag:enemy", columns: ["visible_locked", "type", "tags"]),
        "content#1": (folder: "assets/textures", filter: "rock"),
        "inspector#1": (locked: Some("guid:000000000000000000000000000000a1")),
    },
    closed_tabs: [                              // optional (v5); empty when no tab was closed
        (
            panel: "outliner",
            tab_index: 0,
            was_active: true,
            collapsed: Some(Split(
                axis: Horizontal,
                first: true,
                fraction: 0.17,
                sibling_tabs: ["viewport"],
            )),
        ),
    ],
    grid: Some((plane: "xy", major_every: 4)),  // optional (v5); absent is xz and 10
    motion_db: Some((                           // optional (v5); absent means the window is closed
        open: true,
        path: Some("assets/walk.mmdb.ron"),
        rect: Some((80.0, 60.0, 520.0, 640.0)),
    )),
    pinned_inspectors: [                        // optional (v5)
        (id: "bits:1", rect: (12.0, 24.0, 400.0, 300.0), os_window: true, open: true),
    ],
)
```

- v4 → v5 (ADR-15815) saves the view state a restart has to keep. `closed_tabs` is the slot of each manually closed tab (panel id, index, whether it was active, the tabs before and after it, and `collapsed` when removing it emptied the leaf: a `Split` of axis, which side, fraction and sibling tab ids, or a `Floating` rectangle). Restoring does not put those tabs back into the dock; reopening uses the saved slot, including a leaf that held only that tab. `grid` is the perspective grid's `plane` (`xz`, `xy` or `yz`; an unknown name restores XZ) and `major_every` (clamped to 2..=64); absent restores XZ and 10. `motion_db` is the motion-database editor window while it is open (`path`, `rect` in points) and is also the dock tab `utility:motion_db` beside Motion Matching; absent or closed removes that tab and leaves Motion Matching where it was. An open record sets `path`, and a missing `path` clears one already typed; an absent record leaves a path already typed. `pinned_inspectors` is each remembered pinned Inspector: `id` (`bits:<u64>` or `guid:<32 hex>`), `rect` (`x, y, width, height` in points relative to the main window), `os_window` and `open`. A rectangle that does not fit a connected monitor is moved onto the main window's monitor; it is not replaced by the default cascade. `open: false` keeps the rectangle and does not reopen the window. A guid that the open level lacks is skipped. Every new field defaults, so a version 1 to 4 file reads as version 5 and `regia upgrade-project` rewrites only `format_version` after it requires `root`. A file newer than 5 is refused (`layout_newer`) and left untouched.
- v3 → v4 (ADR-12507, ADR-10216 KI-ED-117 (i), extended by ADR-15350) saves utility panels, per-tool view tabs and extension panel tabs:
  - `utility:<id>` names a utility panel by its definition id (`<plugin>/<name>`, not blank, at most 256 bytes, no control characters; a bad one is dropped like an unknown id). Restoring places a placeholder tab where the file put it, then loads the definition into it; a definition the project no longer has is dropped and listed in `dropped`.
  - `tool:<id>` names one out-of-process editor tool's own dock tab (`Panel::ToolView(id)`, validated by tool id rules `[a-z0-9_-]`, 1–64 bytes; ADR-15350). When restored without the tool installed, the tab stays in its saved dock slot and draws a "not installed" stub.
  - `ext:<id>` names an extension panel tab (`Panel::ExtensionPanel(id, title)`, not blank, at most 256 bytes, no control characters; ADR-15350). When restored before the extension registers (or while unloaded), the tab stays in its saved dock slot showing `(this extension is not loaded)` and updates its title in place once the extension registers.
  - Only transient PIE Game views (`Panel::GameView`) are left unsaved. That step added no field, so a v1 to v3 file read as v4 when version 4 was current; a current editor reads it as version 5 and `regia upgrade-project` still rewrites only the version number. An editor that reads only up to v3 refuses a v4 or v5 file as newer and leaves it untouched.
- v2 → v3 (ADR-8105 (a), P-003) added panel instances: a tab id may be `<panel>#<n>` with `n` 1 to 7 (one digit, no leading zero) for `outliner`, `content` and `inspector` only; the bare id is instance 0, so every v1 and v2 file reads as v3 with one instance of each panel, and `regia upgrade-project` rewrites only its version number. `instances` (default none) holds each instance's state by tab id; every field defaults: `filter` (the search text; Outliner, Content Browser), `folder` (relative to the project root, `assets/textures`; empty is `assets/`; Content Browser), `columns` (the shown column names; an Outliner past the first, whose columns are not in the per-user view state's `main` tree), `locked` (`guid:<32 hex>`; Inspector; a guid the open level lacks restores unlocked). A suffix on another panel or out of range is dropped like an unknown id; an `instances` key naming no tab is not written.

- v1 → v2 added `floating` (default none): a v1 file reads as it is; `regia upgrade-project` rewrites only its version number.
- Unknown panel ids are dropped when the dock is built; nesting deeper than the limit, or too many tabs or windows, is refused.
- A file with a newer `format_version` is refused and left untouched (the editor never overwrites it); `regia upgrade-project` reports its version and never rewrites it.
