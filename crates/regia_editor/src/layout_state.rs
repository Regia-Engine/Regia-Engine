// SPDX-License-Identifier: MPL-2.0
//! Editor-layout version 5 view state: closed tabs, the viewport grid, the motion-database
//! window and pinned Inspector places. Capture and restore live with [`crate::editor_layout::LayoutDoc`].

#[cfg(test)]
mod tests {
    use regia_ecs::prelude::*;

    use crate::editor_layout::{LayoutDoc, WindowRects, default_dock};
    use crate::grid_display::{GridDisplay, GridPlane};
    use crate::inspector::pinned::PinnedWindowPlaces;
    use crate::mm_db_editor::MmDbEditor;
    use crate::shell::Panel;
    use crate::workspaces::DockViews;

    fn snapshot_text(world: &World) -> String {
        let dock = default_dock();
        let views = DockViews::default();
        views
            .persistent_snapshot(&dock, &WindowRects::new(), world)
            .to_text()
    }

    /// KIF-0121: a manually closed tab's slot is in the saved layout, not only this session.
    #[test]
    fn kib_editor_layout_state_closed_tabs_are_in_the_saved_layout() {
        let mut dock = default_dock();
        let mut views = DockViews::default();
        let rects = WindowRects::new();
        assert!(
            views.hide_panel(&mut dock, &rects, Panel::Outliner),
            "setup: the outliner tab closes"
        );
        let text = views.persistent_snapshot(&dock, &rects, &World::new()).to_text();
        assert!(
            text.contains("closed_tabs") && text.contains("outliner"),
            "closed-tab slot history must be serialized so a restart can reopen the outliner where it was; snapshot:\n{text}"
        );
        let again = LayoutDoc::from_text(&text).expect("the snapshot is a layout");
        let round = again.to_text();
        assert!(
            round.contains("closed_tabs"),
            "reading the saved layout must keep the closed-tab record; round trip:\n{round}"
        );
    }

    /// KIF-1793: the grid plane and major interval survive a layout save.
    #[test]
    fn kib_editor_layout_state_grid_plane_and_major_are_saved() {
        let mut world = World::new();
        world.insert_resource(GridDisplay {
            plane: GridPlane::Xy,
            major_every: 4,
        });
        let text = snapshot_text(&world);
        assert!(
            text.contains("xy") && text.contains("major_every") && text.contains('4'),
            "the grid plane and major interval must be fields of the saved layout; snapshot:\n{text}"
        );
        let doc = LayoutDoc::from_text(&text).expect("snapshot reads");
        let back = doc.to_text();
        assert!(
            back.contains("xy") && back.contains("major_every"),
            "an old reader bump must not drop the grid record; round trip:\n{back}"
        );
    }

    /// KIB-245: the motion database window is a saved layout tab and Motion Matching stays put.
    #[test]
    fn kib_editor_layout_state_motion_db_is_a_layout_tab() {
        let mut world = World::new();
        let mut editor = MmDbEditor::default();
        editor.ui.window_open = true;
        editor.path = Some(std::path::PathBuf::from("/maps/walk.mmdb.ron"));
        world.insert_resource(editor);
        let text = snapshot_text(&world);
        assert!(
            text.contains("motion_db") && text.contains("motion_matching"),
            "an open motion database window must be saved beside the Motion Matching tab; snapshot:\n{text}"
        );
        assert!(
            text.contains("walk.mmdb.ron"),
            "the open database path must be in the layout; snapshot:\n{text}"
        );
    }

    /// KIF-1982, KIF-1983, KIF-1984: pinned Inspector rectangles belong to the saved layout.
    #[test]
    fn kib_editor_layout_state_pinned_inspector_geometry_is_saved() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut places = PinnedWindowPlaces::default();
        places.set_rect(entity, [12.0, 24.0, 400.0, 300.0]);
        world.insert_resource(places);
        let text = snapshot_text(&world);
        assert!(
            text.contains("pinned_inspectors") && text.contains("400"),
            "a pinned Inspector's rectangle must be in the saved layout; snapshot:\n{text}"
        );
    }

    /// Version 5 is the saved layout. A version 4 file still reads. A newer file is refused.
    #[test]
    fn kib_editor_layout_state_version_five_reads_v4_and_refuses_newer() {
        let fresh = LayoutDoc::from_dock(&default_dock()).to_text();
        assert!(
            fresh.contains("format_version: 5"),
            "a layout saved by this editor is version 5; got:\n{fresh}"
        );
        let old = LayoutDoc::from_text(
            "(format_version: 4, root: Tabs(tabs: [\"viewport\", \"outliner\"], active: 0))",
        )
        .expect("a version 4 layout still reads");
        assert_eq!(
            old.format_version, 5,
            "reading a version 4 file brings it to version 5"
        );
        assert_eq!(
            LayoutDoc::from_text("(format_version: 6, root: Tabs(tabs: [\"viewport\"], active: 0))")
                .expect_err("newer than 5")
                .code(),
            "layout_newer"
        );
    }

    /// KIF-0121: a restart reopens the closed tab in the leaf it left, not on the focused leaf.
    #[test]
    fn kib_editor_layout_state_closed_tab_reopens_in_its_slot() {
        let mut dock = default_dock();
        let mut views = DockViews::default();
        let rects = WindowRects::new();
        assert!(views.hide_panel(&mut dock, &rects, Panel::Outliner));
        assert!(dock.find_tab(&Panel::Outliner).is_none(), "the tab is closed");
        let text = views.persistent_snapshot(&dock, &rects, &World::new()).to_text();
        let doc = LayoutDoc::from_text(&text).expect("saved layout");
        let (mut restored, _) = doc.to_dock().expect("dock");
        assert!(
            restored.find_tab(&Panel::Outliner).is_none(),
            "a restart shows the tab closed"
        );
        let mut fresh = DockViews::default();
        fresh.import_closed_slots(&doc.closed_tabs);
        assert!(
            fresh.restore_hidden_slot(&mut restored, Panel::Outliner, true),
            "the saved slot must place the tab"
        );
        let path = restored.find_tab(&Panel::Outliner).expect("outliner is back");
        let leaf = restored.leaf(path.node_path()).expect("leaf");
        assert_eq!(
            leaf.tabs.as_slice(),
            &[Panel::Outliner],
            "reopen keeps the outliner in its own leaf"
        );
    }

    /// KIF-1793 and KIB-245: a version 4 file restores the built-in grid and a closed database window.
    #[test]
    fn kib_editor_layout_state_old_layout_restores_view_defaults() {
        let mut world = World::new();
        world.insert_resource(GridDisplay {
            plane: GridPlane::Xy,
            major_every: 4,
        });
        let mut editor = MmDbEditor::default();
        editor.ui.window_open = true;
        editor.path = Some(std::path::PathBuf::from("assets/walk.mmdb.ron"));
        world.insert_resource(editor);
        let old = LayoutDoc::from_text(
            "(format_version: 4, root: Tabs(tabs: [\"viewport\", \"motion_matching\"], active: 0))",
        )
        .expect("version 4 reads");
        crate::editor_layout::apply_saved_view_state(&mut world, &old);
        let grid = world.resource::<GridDisplay>();
        assert_eq!(grid.plane, GridPlane::Xz);
        assert_eq!(grid.major_every, 10);
        let editor = world.resource::<MmDbEditor>();
        assert!(
            !editor.ui.window_open,
            "an old layout has no open database window"
        );
        assert!(
            editor.path.is_some(),
            "closing the window from an old layout keeps a path the user already typed"
        );
        let closed = snapshot_text(&world);
        assert!(closed.contains("motion_matching"), "{closed}");
        assert!(
            !closed.contains("motion_db"),
            "a closed database window is not a layout tab; snapshot:\n{closed}"
        );

        let bad = LayoutDoc::from_text(
            "(format_version: 5, root: Tabs(tabs: [\"viewport\"], active: 0), grid: Some((plane: \"nope\", major_every: 1)))",
        )
        .expect("unknown plane still parses");
        crate::editor_layout::apply_saved_view_state(&mut world, &bad);
        let grid = world.resource::<GridDisplay>();
        assert_eq!(grid.plane, GridPlane::Xz, "an unknown plane restores XZ");
        assert_eq!(grid.major_every, 2, "a major interval below 2 clamps to 2");
    }

    /// An open motion-database record replaces the path. A record with no path clears one
    /// already typed. An absent record still leaves that path (covered by the old-layout test).
    #[test]
    fn kib_editor_layout_state_open_motion_db_record_sets_the_path() {
        let mut world = World::new();
        let mut editor = MmDbEditor::default();
        editor.path = Some(std::path::PathBuf::from("assets/old.mmdb.ron"));
        world.insert_resource(editor);
        let open_without_path = LayoutDoc::from_text(
            "(format_version: 5, root: Tabs(tabs: [\"viewport\"], active: 0), motion_db: Some((open: true)))",
        )
        .expect("open record");
        crate::editor_layout::apply_saved_view_state(&mut world, &open_without_path);
        let editor = world.resource::<MmDbEditor>();
        assert!(editor.ui.window_open, "the record opens the window");
        assert!(
            editor.path.is_none(),
            "an open record with no path must clear a path already typed, got {:?}",
            editor.path
        );
        let open_with_path = LayoutDoc::from_text(
            "(format_version: 5, root: Tabs(tabs: [\"viewport\"], active: 0), motion_db: Some((open: true, path: Some(\"assets/walk.mmdb.ron\"))))",
        )
        .expect("path record");
        crate::editor_layout::apply_saved_view_state(&mut world, &open_with_path);
        let path = world.resource::<MmDbEditor>().path.clone();
        assert_eq!(
            path.as_deref(),
            Some(std::path::Path::new("assets/walk.mmdb.ron")),
            "an open record's path replaces the previous one"
        );
    }
}
