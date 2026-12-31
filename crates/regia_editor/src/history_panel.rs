// SPDX-License-Identifier: MPL-2.0
//! Shared undo history: chronological entries, jump-to boundaries and command details.
//! Open through Window → Undo History or `editor.layout_apply { open: "undo_history" }`.

use regia_ecs::prelude::*;

use crate::command::{HistoryEntry, UndoStack};

#[derive(Resource, Default)]
struct HistoryPanel {
    selected: usize,
    acted_frame: Option<u64>,
    error: Option<String>,
    /// The entries and row labels of the last stack state drawn (ADR-10809).
    cache: Option<HistoryRows>,
    /// Input field for creating a new history marker.
    marker_name: String,
    /// Marker id awaiting restore confirmation in the Undo History panel.
    confirm_restore: Option<String>,
    /// Marker id currently being renamed and its new name draft.
    renaming: Option<(String, String)>,
    /// Status message from the last marker operation.
    marker_status: Option<String>,
}

/// The history as of one undo stack state: its entries and each row's label. Rebuilt only when
/// [`HistoryRows::key_of`] changes, so a settled panel neither clones every description nor
/// formats every label each draw (v08-perf-editor-idle).
struct HistoryRows {
    key: u64,
    entries: Vec<HistoryEntry>,
    /// One label per boundary: row 0 is the state before the retained history.
    labels: Vec<String>,
}

impl HistoryRows {
    /// The stack's history revision: every edit, merge (a file-only one too), undo, redo, or the
    /// cap dropping the oldest entry changes it. The state id and depths are not enough: a
    /// file-only merge or a file-only push at the cap keeps all three (ADR-10865).
    fn key_of(stack: &UndoStack) -> u64 {
        stack.revision()
    }

    fn build(stack: &UndoStack) -> Self {
        let entries = stack.history();
        let current = stack.undo_depth();
        let mut labels = Vec::with_capacity(entries.len() + 1);
        labels.push(tr!(
            "ed-history-panel-before-retained-history",
            "0 · Before retained history"
        ));
        for (offset, entry) in entries.iter().enumerate() {
            let index = offset + 1;
            let mut suffix = String::new();
            if let Some(origin) = &entry.collab {
                if origin.remote {
                    suffix.push_str(&format!(" · Remote: {} ({})", origin.author_name, origin.author));
                } else {
                    suffix.push_str(&format!(" · {} ({})", origin.author_name, origin.author));
                }
                if !origin.undoable {
                    suffix.push_str(" · No longer undoable");
                }
            }
            if index == current {
                suffix.push_str(" · Current");
            } else if index > current {
                suffix.push_str(" · Redo");
            }
            labels.push(format!(
                "{index} · {} · {}{suffix}",
                entry.description,
                entry.documents.join(", "),
            ));
        }
        Self {
            key: Self::key_of(stack),
            entries,
            labels,
        }
    }
}

thread_local! {
    /// How many times the panel rebuilt its rows on this thread (tests count it).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ROW_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many rows the last draw on this thread laid out.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ROWS_LAID_OUT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times the Undo History panel rebuilt its rows from the undo stack on the calling
/// thread. A settled panel draws without a rebuild (ADR-10809).
#[must_use]
pub fn row_builds() -> u64 {
    ROW_BUILDS.with(std::cell::Cell::get)
}

/// How many history rows the last Undo History pass on the calling thread laid out: the rows in
/// view, not the whole retained history (ADR-10809).
#[must_use]
pub fn rows_laid_out() -> usize {
    ROWS_LAID_OUT.with(std::cell::Cell::get)
}

/// Draws the history only when its dock tab is visible. Buttons use the current theme and
/// point sizes, so appearance scaling and ordinary Tab/Enter/Space navigation apply. Only the
/// rows in view are laid out (`ScrollArea::show_rows`), and the rows are rebuilt only when the
/// undo stack's state changes.
pub fn history_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("undo_history_panel").entered();
    let mut panel = world.remove_resource::<HistoryPanel>().unwrap_or_default();
    let (current, transaction) = match world.get_resource::<UndoStack>() {
        Some(stack) => {
            if panel
                .cache
                .as_ref()
                .is_none_or(|cache| cache.key != HistoryRows::key_of(stack))
            {
                ROW_BUILDS.with(|count| count.set(count.get() + 1));
                panel.cache = Some(HistoryRows::build(stack));
            }
            (stack.undo_depth(), stack.transaction_label().map(str::to_owned))
        }
        None => {
            panel.cache = None;
            (0, None)
        }
    };
    let rows = panel.cache.take();
    let (entries, labels): (&[HistoryEntry], &[String]) = match &rows {
        Some(rows) => (rows.entries.as_slice(), rows.labels.as_slice()),
        None => (&[], &[]),
    };
    let before = [tr!(
        "ed-history-panel-before-retained-history",
        "0 · Before retained history"
    )];
    let labels = if labels.is_empty() { &before[..] } else { labels };
    panel.selected = panel.selected.min(entries.len());
    ui.label(tr!(
        "ed-history-panel-applied-available-to-redo",
        "{ $current } applied · { $n } available to redo",
        current = current,
        n = entries.len().saturating_sub(current)
    ));
    if let Some(label) = &transaction {
        ui.label(tr!(
            "ed-history-panel-transaction-in-progress",
            "Transaction in progress: { $label }",
            label = label
        ));
    }
    if matches!(world.get_resource::<crate::collab::coedit::CoeditSession>(), Some(crate::collab::coedit::CoeditSession::Client {client, ..}) if client.counters.snapshots > 0)
    {
        ui.label(tr!(
            "ed-history-panel-collab-cleared",
            "Undo history cleared by co-editing snapshot resync."
        ));
    }
    if let Some(notice) = world
        .get_resource::<crate::command::UndoNotice>()
        .and_then(|n| n.0.as_deref())
    {
        ui.colored_label(crate::theme::tokens(world).warn, notice);
    }
    let mut requested = None;
    // Every row is one button line: the taller of the interact size and a padded button text.
    let row_height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y);
    egui::ScrollArea::vertical()
        .id_salt("undo_history_entries")
        .show_rows(ui, row_height, labels.len(), |ui, range| {
            ROWS_LAID_OUT.with(|count| count.set(range.len()));
            for index in range {
                let collab = index
                    .checked_sub(1)
                    .and_then(|i| entries.get(i))
                    .and_then(|e| e.collab.as_ref());
                let response = ui
                    .push_id(index, |ui| {
                        ui.horizontal(|ui| {
                            if let Some(origin) = collab {
                                let color = crate::collab::slot_color(world, origin.color_slot);
                                let dot = ui.label(egui::RichText::new("●").color(color));
                                let _ = crate::a11y_audit::name(
                                    dot,
                                    egui::WidgetType::Label,
                                    &tr!(
                                        "ed-history-panel-collab-author",
                                        "Author: { $name } ({ $id })",
                                        name = origin.author_name,
                                        id = origin.author
                                    ),
                                );
                            }
                            let button = crate::agent_parity::action_enabled(
                                ui,
                                transaction.is_none(),
                                &crate::agent_parity::HISTORY_JUMP,
                                Some(labels[index].clone()),
                            );
                            if let Some(entry) = index.checked_sub(1).and_then(|i| entries.get(i)) {
                                ui.weak(format!(
                                    "{} · {}",
                                    entry.author.display_label(),
                                    crate::history_author::format_utc_hms(entry.utc_unix_ms),
                                ));
                            }
                            button
                        })
                        .inner
                    })
                    .inner;
                if response.has_focus() || response.hovered() {
                    panel.selected = index;
                }
                if response.clicked() {
                    panel.selected = index;
                    requested = Some(index);
                }
            }
        });
    ui.separator();
    ui.heading(tr!("ed-history-panel-change-details", "Change details"));
    if let Some(entry) = panel.selected.checked_sub(1).and_then(|index| entries.get(index)) {
        details(ui, entry);
    } else {
        ui.label(tr!(
            "ed-history-panel-the-state-before-the-oldest",
            "The state before the oldest retained edit."
        ));
    }
    panel.cache = rows;
    // Egui may request a second layout pass: mutations happen once per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    if panel.acted_frame != Some(frame)
        && let Some(index) = requested
    {
        panel.acted_frame = Some(frame);
        panel.error = crate::command::jump_world(world, index)
            .err()
            .map(|error| error.to_string());
    }
    if let Some(error) = &panel.error {
        ui.label(error);
    }
    if crate::matgraph_editor::project_root(world).is_some() {
        markers_section(ui, world, &mut panel, frame);
    }
    world.insert_resource(panel);
}

fn markers_section(ui: &mut egui::Ui, world: &mut World, panel: &mut HistoryPanel, frame: u64) {
    ui.separator();
    ui.heading(tr!("ed-history-panel-markers", "History markers"));
    let mut pending_action: Option<serde_json::Value> = None;
    let mut create_name: Option<String> = None;
    ui.horizontal(|ui| {
        ui.add(
            crate::controls::floor_singleline(ui, &mut panel.marker_name)
                .hint_text(tr!("ed-history-panel-marker-name-hint", "Marker name"))
                .id(egui::Id::new("history-marker-name")),
        );
        if crate::agent_parity::action_enabled(
            ui,
            !panel.marker_name.trim().is_empty(),
            &crate::agent_parity::HISTORY_MARK,
            None,
        )
        .clicked()
        {
            create_name = Some(panel.marker_name.clone());
        }
    });
    if let Ok(list) =
        crate::history_markers::editor_history_markers(world, &serde_json::json!({"action": "list"}))
    {
        if let Some(ver) = list["skipped_newer_version"].as_u64() {
            ui.label(tr!(
                "ed-history-panel-markers-skipped",
                "History markers file is version { $version } (newer than this editor) and was skipped.",
                version = ver
            ));
        }
        if let Some(markers) = list["markers"].as_array() {
            for marker in markers {
                let Some(id) = marker["id"].as_str() else {
                    continue;
                };
                let name = marker["name"].as_str().unwrap_or_default();
                let ms = marker["utc_unix_ms"].as_u64().unwrap_or(0);
                let incomplete = marker["incomplete"] == true;
                let suffix = if incomplete { " (incomplete)" } else { "" };
                ui.push_id(id, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{name}{suffix} · {}",
                            crate::history_author::format_utc_hms(ms)
                        ));
                        if crate::agent_parity::action_enabled(
                            ui,
                            !incomplete,
                            &crate::agent_parity::HISTORY_MARKER_RESTORE,
                            None,
                        )
                        .clicked()
                        {
                            panel.confirm_restore = Some(id.to_string());
                        }
                        if crate::agent_parity::action_button(ui, &crate::agent_parity::HISTORY_MARKER_RENAME)
                            .clicked()
                        {
                            panel.renaming = Some((id.to_string(), name.to_string()));
                        }
                        if crate::agent_parity::action_button(ui, &crate::agent_parity::HISTORY_MARKER_DELETE)
                            .clicked()
                        {
                            pending_action = Some(serde_json::json!({
                                "action": "delete",
                                "marker": id,
                            }));
                        }
                    });
                    if panel.confirm_restore.as_deref() == Some(id) {
                        ui.horizontal(|ui| {
                            ui.label(tr!(
                                "ed-history-panel-restore-warning",
                                "Restore replaces open documents (one Undo reverts all):"
                            ));
                            if ui
                                .button(tr!("ed-history-panel-confirm-restore", "Confirm restore"))
                                .clicked()
                            {
                                pending_action = Some(serde_json::json!({
                                    "action": "restore",
                                    "marker": id,
                                    "confirm": true,
                                }));
                                panel.confirm_restore = None;
                            }
                            if ui.button(tr!("ed-history-panel-cancel", "Cancel")).clicked() {
                                panel.confirm_restore = None;
                            }
                        });
                    }
                    let mut clear_renaming = false;
                    if let Some((renaming_id, draft)) = &mut panel.renaming
                        && renaming_id == id
                    {
                        ui.horizontal(|ui| {
                            ui.add(crate::controls::floor_text_line(ui, draft));
                            if ui
                                .button(tr!("ed-history-panel-save-name", "Save name"))
                                .clicked()
                            {
                                pending_action = Some(serde_json::json!({
                                    "action": "rename",
                                    "marker": id,
                                    "name": draft.clone(),
                                }));
                                clear_renaming = true;
                            }
                            if ui.button(tr!("ed-history-panel-cancel", "Cancel")).clicked() {
                                clear_renaming = true;
                            }
                        });
                    }
                    if clear_renaming {
                        panel.renaming = None;
                    }
                });
            }
        }
    }
    if panel.acted_frame != Some(frame) {
        if let Some(name) = create_name {
            panel.acted_frame = Some(frame);
            match crate::history_markers::create_marker(world, &name, None) {
                Ok(record) => {
                    panel.marker_name.clear();
                    panel.marker_status = Some(format!(
                        "Created marker \"{}\" ({} documents)",
                        record.name,
                        record.versions.len()
                    ));
                }
                Err(err) => panel.marker_status = Some(err.message),
            }
        } else if let Some(req) = pending_action {
            panel.acted_frame = Some(frame);
            match crate::history_markers::editor_history_markers(world, &req) {
                Ok(result) => {
                    if req["action"] == "restore" {
                        let skipped = result["not_in_marker"]
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_default();
                        let mut msg = format!(
                            "Restored marker \"{}\"",
                            result["name"].as_str().unwrap_or_default()
                        );
                        if !skipped.is_empty() {
                            msg.push_str(&format!(" (left untouched: {skipped})"));
                        }
                        if result["git_available"] == true {
                            msg.push_str(". Code and raw files outside editor documents can be reverted via Git (editor.vcs_*).");
                        }
                        panel.marker_status = Some(msg);
                    } else {
                        panel.marker_status = None;
                    }
                }
                Err(err) => panel.marker_status = Some(err.message),
            }
        }
    }
    if let Some(status) = &panel.marker_status {
        ui.label(status);
    }
}

fn details(ui: &mut egui::Ui, entry: &HistoryEntry) {
    ui.label(&entry.description);
    ui.weak(tr!(
        "ed-history-panel-author",
        "Author: { $author } · { $time }",
        author = entry.author.display_label(),
        time = crate::history_author::format_utc_hms(entry.utc_unix_ms)
    ));
    if let Some(origin) = &entry.collab {
        ui.label(tr!(
            "ed-history-panel-collab-author",
            "Author: { $name } ({ $id })",
            name = origin.author_name,
            id = origin.author
        ));
        if !origin.undoable {
            ui.label(tr!(
                "ed-history-panel-no-longer-undoable",
                "No longer undoable: another commit changed these entities."
            ));
        }
    }
    if entry.touched.is_empty() {
        ui.label(tr!(
            "ed-history-panel-this-command-does-not-report",
            "This command does not report detailed changes."
        ));
    }
    for touch in &entry.touched {
        ui.label(tr!(
            "ed-history-panel-document",
            "Document: { $document }",
            document = touch.document
        ));
        if let Some(entity) = touch.entity {
            ui.label(tr!(
                "ed-history-panel-entity",
                "Entity: { $entity }",
                entity = entity
            ));
        }
        if let Some(guid) = &touch.guid {
            ui.label(tr!(
                "ed-history-panel-entity-guid",
                "Entity guid: { $guid }",
                guid = guid
            ));
        }
        if let Some(asset) = &touch.asset {
            ui.label(tr!("ed-history-panel-asset", "Asset: { $asset }", asset = asset));
        }
        if let Some(property) = &touch.property {
            ui.label(tr!(
                "ed-history-panel-property",
                "Property: { $property }",
                property = property
            ));
        }
    }
}

#[derive(Resource, Default)]
struct OpenFrame(Option<u64>);

/// Claims the Window-menu action once per egui frame, including repeated layout passes.
pub(crate) fn open_once(world: &mut World, frame: u64) -> bool {
    let mut last = world.get_resource_or_insert_with::<OpenFrame>(Default::default);
    if last.0 == Some(frame) {
        return false;
    }
    last.0 = Some(frame);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::EditorCommand;

    #[derive(Resource, Default)]
    struct Count(usize);
    struct Edit;
    impl EditorCommand for Edit {
        fn apply(&mut self, world: &mut World) {
            world.resource_mut::<Count>().0 += 1;
        }
        fn revert(&mut self, world: &mut World) {
            world.resource_mut::<Count>().0 -= 1;
        }
        fn merge(&mut self, _: &dyn EditorCommand) -> bool {
            false
        }
        fn description(&self) -> String {
            "Count edit".into()
        }
    }

    #[test]
    fn keyboard_tab_enter_jumps_without_a_pointer_at_two_scales() {
        for scale in [1.0, 1.75] {
            let context = egui::Context::default();
            context.set_zoom_factor(scale);
            let mut world = World::new();
            world.insert_resource(Count(1));
            let mut stack = UndoStack::new();
            stack.push(Box::new(Edit));
            world.insert_resource(stack);
            use crate::canvas_keys::test_input::{frame, key, tab_to};
            frame(&context, [600.0, 400.0], vec![], |ui| {
                history_panel(ui, &mut world)
            });
            tab_to(
                &context,
                [600.0, 400.0],
                "0 · Before retained history",
                false,
                8,
                |ui| history_panel(ui, &mut world),
            );
            frame(
                &context,
                [600.0, 400.0],
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| history_panel(ui, &mut world),
            );
            assert_eq!(world.resource::<Count>().0, 0, "Enter jumps to boundary zero");
            assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
            tab_to(
                &context,
                [600.0, 400.0],
                "1 · Count edit · level · Redo",
                false,
                8,
                |ui| history_panel(ui, &mut world),
            );
            frame(
                &context,
                [600.0, 400.0],
                vec![key(egui::Key::Space, egui::Modifiers::NONE)],
                |ui| history_panel(ui, &mut world),
            );
            assert_eq!(world.resource::<Count>().0, 1, "Space redoes the entry");
        }
    }

    /// ADR-10809: a settled panel reuses its rows; an edit, an undo and a redo rebuild them once;
    /// a long history in a short panel lays out only the rows in view.
    #[test]
    fn settled_panel_reuses_rows_and_lays_out_only_visible_rows() {
        let context = egui::Context::default();
        let mut world = World::new();
        world.insert_resource(Count(1000));
        let mut stack = UndoStack::new();
        for _ in 0..500 {
            stack.push(Box::new(Edit));
        }
        world.insert_resource(stack);
        use crate::canvas_keys::test_input::frame;
        let draw = |world: &mut World| {
            frame(&context, [400.0, 300.0], vec![], |ui| history_panel(ui, world));
            rows_laid_out()
        };
        let builds = row_builds();
        let first = draw(&mut world);
        assert_eq!(row_builds(), builds + 1, "the first draw builds the rows");
        for _ in 0..3 {
            draw(&mut world);
        }
        assert_eq!(row_builds(), builds + 1, "settled draws reuse the rows");
        assert!(
            first > 0 && first < 50,
            "only the rows in view are drawn: {first} of 501"
        );
        assert!(world.resource_scope(|world, mut stack: Mut<UndoStack>| stack.undo(world)));
        draw(&mut world);
        assert_eq!(row_builds(), builds + 2, "an undo rebuilds once");
        assert!(world.resource_scope(|world, mut stack: Mut<UndoStack>| stack.redo(world)));
        draw(&mut world);
        draw(&mut world);
        assert_eq!(row_builds(), builds + 3, "a redo rebuilds once");
    }

    /// A file-only edit: it stays undoable and does not move the level's state id (the input-map
    /// and material-graph case `UndoStack::push` documents).
    struct FileOnly {
        label: String,
        /// When set, a later `FileOnly` is absorbed and this entry's label becomes that one's.
        merges: bool,
    }

    impl EditorCommand for FileOnly {
        fn apply(&mut self, _world: &mut World) {}

        fn revert(&mut self, _world: &mut World) {}

        fn merge(&mut self, next: &dyn EditorCommand) -> bool {
            if !self.merges {
                return false;
            }
            let Some(next) = crate::command::downcast_to::<Self>(next) else {
                return false;
            };
            self.label.clone_from(&next.label);
            true
        }

        fn changes_level_state(&self) -> bool {
            false
        }

        fn description(&self) -> String {
            self.label.clone()
        }
    }

    fn row_labels(ctx: &egui::Context, world: &mut World) -> Vec<String> {
        use crate::canvas_keys::test_input::{frame, labels_of};
        let update = frame(ctx, [420.0, 360.0], vec![], |ui| history_panel(ui, world));
        labels_of(&update, egui::accesskit::Role::Button)
    }

    /// ADR-10809's cache key is `(state_id, undo_depth, redo_depth)`. A file-only merge keeps all
    /// three (the stack reuses the state id on purpose) while the entry's description changes.
    /// The panel must show the merged description. Review ADR-10854.
    #[test]
    fn review10854_file_only_merge_refreshes_the_history_row() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let mut stack = UndoStack::new();
        stack.push(Box::new(FileOnly {
            label: "Brush size 1".into(),
            merges: true,
        }));
        world.insert_resource(stack);
        let first = row_labels(&ctx, &mut world);
        assert!(
            first.iter().any(|label| label.contains("Brush size 1")),
            "the first draw shows the entry: {first:?}"
        );
        let key = {
            let stack = world.resource::<UndoStack>();
            (stack.state_id(), stack.undo_depth(), stack.redo_depth())
        };
        world.resource_mut::<UndoStack>().push(Box::new(FileOnly {
            label: "Brush size 4".into(),
            merges: true,
        }));
        {
            let stack = world.resource::<UndoStack>();
            assert_eq!(
                (stack.state_id(), stack.undo_depth(), stack.redo_depth()),
                key,
                "a file-only merge does not move the cache key"
            );
            assert_eq!(
                stack.history()[0].description,
                "Brush size 4",
                "the stack itself has the merged description"
            );
        }
        let labels = row_labels(&ctx, &mut world);
        assert!(
            labels.iter().any(|label| label.contains("Brush size 4")),
            "the row must show the merged description, not the cached one: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.contains("Brush size 1")),
            "the pre-merge label must be gone: {labels:?}"
        );
    }

    /// At `UNDO_CAP`, a new file-only entry drops the oldest and the depth stays put, so the
    /// same cache key misses the replacement. Review ADR-10854.
    #[test]
    fn review10854_file_only_entry_past_the_cap_refreshes_the_history_rows() {
        use crate::command::UNDO_CAP;
        let ctx = egui::Context::default();
        let mut world = World::new();
        let mut stack = UndoStack::new();
        for n in 0..UNDO_CAP {
            stack.push(Box::new(FileOnly {
                label: format!("file-{n:04}"),
                merges: false,
            }));
        }
        world.insert_resource(stack);
        let builds = row_builds();
        let first = row_labels(&ctx, &mut world);
        assert!(
            first.iter().any(|label| label.contains("file-0000")),
            "the oldest entry is on screen before the cap drops it: {first:?}"
        );
        assert_eq!(row_builds(), builds + 1, "the first draw builds the rows");
        let key = {
            let stack = world.resource::<UndoStack>();
            (stack.state_id(), stack.undo_depth(), stack.redo_depth())
        };
        world.resource_mut::<UndoStack>().push(Box::new(FileOnly {
            label: format!("file-{UNDO_CAP:04}"),
            merges: false,
        }));
        {
            let stack = world.resource::<UndoStack>();
            assert_eq!(stack.undo_depth(), UNDO_CAP, "the cap keeps the depth");
            assert_eq!(
                (stack.state_id(), stack.undo_depth(), stack.redo_depth()),
                key,
                "dropping the oldest file-only entry does not move the cache key"
            );
            assert_eq!(stack.history()[0].description, "file-0001");
        }
        let labels = row_labels(&ctx, &mut world);
        assert_eq!(
            row_builds(),
            builds + 2,
            "the panel rebuilds after the cap drops an entry"
        );
        assert!(
            labels.iter().any(|label| label.contains("file-0001")),
            "the new oldest entry is shown: {labels:?}"
        );
        assert!(
            !labels.iter().any(|label| label.contains("file-0000")),
            "the dropped entry is not still shown: {labels:?}"
        );
    }

    /// ADR-10865: `UndoStack::revision` moves on every change `history()` can show (a push, a
    /// file-only merge, an undo, a redo) and stays on reads, a seal and a save; a new stack never
    /// repeats an old stack's revision once it changed.
    #[test]
    fn the_undo_revision_moves_with_every_history_change() {
        let mut world = World::new();
        world.insert_resource(Count(0));
        let mut stack = UndoStack::new();
        assert_eq!(stack.revision(), 0, "an untouched stack");
        let mut seen = vec![stack.revision()];
        let mut moved = |stack: &UndoStack, what: &str| {
            assert!(!seen.contains(&stack.revision()), "{what} moves the revision");
            seen.push(stack.revision());
        };
        stack.push(Box::new(Edit));
        moved(&stack, "a push");
        stack.push(Box::new(FileOnly {
            label: "Brush 1".into(),
            merges: true,
        }));
        moved(&stack, "a file-only push");
        stack.push(Box::new(FileOnly {
            label: "Brush 2".into(),
            merges: true,
        }));
        moved(&stack, "a file-only merge");
        stack.undo(&mut world);
        moved(&stack, "an undo");
        stack.redo(&mut world);
        moved(&stack, "a redo");
        let before = stack.revision();
        let _ = stack.history();
        stack.seal();
        stack.mark_saved();
        assert_eq!(stack.revision(), before, "reads, a seal and a save keep it");
        let mut other = UndoStack::new();
        other.push(Box::new(Edit));
        assert!(
            !seen.contains(&other.revision()),
            "another stack never repeats a revision"
        );
    }
}
