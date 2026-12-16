# `.regia/editor_view.ron` (editor view state, v2)

Spec: ADR-7204, ADR-7275, ADR-12507 (v2), ADR-14089 (Foundation F2 per-pane view state). Per project, user-local (`.regia/` is not under version control): the recent levels, each level's perspective camera, viewport layout, focused pane, per-pane view state (view kind, camera pose, orthographic zoom, field of view, view mode, quality preset and non-default show flags), camera bookmarks, locked/hidden entities, 2D guides, and the UI designer preview. Registered in `cargo xtask check-formats` and `regia upgrade-project` as `editor-view-state` (ADR-7902; the shape is guarded through `regia_core::editor_formats`, kept equal to the editor's types by `regia_editor`'s `user_formats` tests). Fuzz target `editor.view_state` (`regia_editor::baseline_fuzz`); corpus fixture `crates/regia_agent/tests/fixtures/format-corpus/editor-view-state/` (loaded by `crates/regia_editor/tests/format_corpus.rs`).

```ron
(
    format_version: 2,                          // 1 or 2; missing reads as 2
    recent_levels: ["assets/maps/arena.level.ron"],
    levels: {
        "assets/maps/arena.level.ron": (
            camera: Some((target: (0.0, 1.0, 0.0), distance: 12.0, yaw: 0.6, pitch: -0.4, speed: 8.0, fov_deg: 75.0)),
            bookmarks: {1: (target: (4.0, 0.0, -2.0), distance: 6.0, yaw: 1.2, pitch: -0.3, speed: 8.0, fov_deg: 60.0)},
            locked: [],                         // entity GUIDs
            layout: Some("one_large_two"),      // v2 (F2): optional layout preset name
            active_pane: Some(1),               // v2 (F2): optional focused pane index 0-3
            panes: {                            // v2 (F2): per-pane view state by index 0-3; optional
                0: (
                    kind: "perspective",
                    camera: (target: (0.0, 1.0, 0.0), distance: 12.0, yaw: 0.6, pitch: -0.4, speed: 8.0, fov_deg: 75.0),
                    view_mode: Some("unlit"),
                    quality: Some("game"),
                    show: {"grid": false, "colliders": true},
                ),
                1: (
                    kind: "top",
                    camera: (target: (4.0, 0.0, -2.0), distance: 30.0, yaw: 0.0, pitch: 1.57, speed: 6.0, fov_deg: 60.0),
                    view_mode: Some("wireframe_only"),
                    quality: Some("desktop_low"),
                    show: {"post_volumes": true},
                ),
            },
        ),
    },
    ui_designer: Some((size: (1920.0, 1080.0), safe_area: (0.0, 0.0, 0.0, 0.0), theme: None)),  // optional
)
```

- Every field is optional (`#[serde(default)]`); a camera pose that is not finite or out of range is ignored, and unknown view modes, quality presets or show-flag names are ignored.
- A file with a newer `format_version` is refused and left untouched (the editor never overwrites it); `regia upgrade-project` reports its version and never rewrites it.
- `layout`, `active_pane` and `panes` (v2, Foundation F2, ADR-14089) hold the level's viewport layout (`single`, `side_by_side`, `stacked`, `one_large_two`, `quad`), focused pane index (`0..=3`) and each pane's view state by pane index (`0..=3`): `kind` (`perspective`, `top`, `front`, `side`, `bottom`, `back`, `opposite_side`), `camera` (pose, orthographic zoom `distance` and per-pane `fov_deg`), optional `view_mode` (absent means `"lit"`), optional `quality` (absent means `"editor"`), and `show` (only flags that differ from `ShowFlags::default()`). When the level opens, every saved pane is restored while keeping each pane's session clip planes. The agent method `editor.view_state` lists them per level as `layout`, `active_pane`, and `panes: [{pane, kind, camera, view_mode, quality, show}]`.
- Version 1 -> 2 (ADR-12507): added `panes` with each orthographic pane's `kind` and `camera` (defaulting to empty for v1 files).
- Unreleased v2 extension (ADR-14089, no version bump because v2 has not shipped in a release tag): added `#[serde(default)]` fields `LevelView::{layout, active_pane}` and `PaneView::{view_mode, quality, show}`, so v1 and pre-ADR-14089 v2 files load unchanged and write back as v2 on the next save.
