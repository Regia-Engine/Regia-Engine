// SPDX-License-Identifier: MPL-2.0
//! The API Reference panel (HLP-05, ADR-13621, `book/user-guide/editor-guide/api-reference.md`):
//! the view of [`crate::api_reference`]'s offline index. A search box and a kind filter list the
//! matching entries grouped by kind; the open page shows an entry's badges, signature, summary,
//! details, example (with a Copy button) and members; a find bar counts the page's matches and
//! steps a highlighted current match.
//!
//! The search runs a bounded number of entries per frame ([`SEARCH_STEP_BUDGET`]) and the result
//! list draws only its visible rows, so a large index costs the same per frame as a small one.
//!
//! Keyboard: the search box takes focus when the panel opens. Up and Down move the selected
//! result, Enter opens it (the best match when nothing is selected), Escape empties the search
//! (then closes the panel). Ctrl+F moves to the find bar, where Enter steps to the next match,
//! Shift+Enter to the previous one and Escape empties it. Every control is reachable with Tab.
//!
//! Everything here is view state: nothing goes on the undo stack.

use std::ops::Range;

use regia_ecs::prelude::*;

use crate::agent_parity::{
    API_REFERENCE_BACK, API_REFERENCE_COPY, API_REFERENCE_FIND_NEXT, API_REFERENCE_FIND_PREVIOUS,
    API_REFERENCE_OPEN_ENTRY, action_enabled, action_selectable,
};
use crate::api_reference::{
    ApiEntry, ApiIndex, ApiReference, Badge, EntryKind, FindLabel, SearchRunner, ensure_index, find_ranges,
};

/// Index entries one frame's search step looks at.
pub const SEARCH_STEP_BUDGET: usize = 2000;
/// Pages the Back button remembers.
pub const MAX_HISTORY: usize = 64;
/// Members a page lists before an "and n more" line.
pub const MAX_MEMBERS_SHOWN: usize = 200;
/// The panel width (points) from which the result list and the page sit side by side.
const TWO_COLUMN_WIDTH: f32 = 520.0;

/// One row of the result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// A kind's group header and its number of results.
    Group { kind: EntryKind, count: usize },
    /// An entry, by index position.
    Entry(usize),
}

/// The panel's own view state, beside [`ApiReference`].
#[derive(Resource, Debug, Default)]
pub struct ApiReferencePanel {
    runner: Option<SearchRunner>,
    /// The query and kind filter `runner` searches for.
    key: Option<(String, Option<EntryKind>)>,
    /// The `ApiIndex` instance `runner` and `rows` index into.
    index: Option<std::sync::Weak<ApiIndex>>,
    /// How many entries `runner` had looked at when `rows` was built.
    rows_progress: usize,
    rows: Vec<Row>,
    best: Option<usize>,
    total: usize,
    /// The selected result, by index position.
    selected: Option<usize>,
    /// Move the keyboard focus to the search box on the next frame.
    focus_search: bool,
    /// Move the keyboard focus to the find bar on the next frame.
    focus_find: bool,
    /// Scroll the result list to the selected row on the next frame.
    scroll_to_selected: bool,
    /// Scroll the page to the current find match on the next frame.
    scroll_to_match: bool,
    /// Pages left by following a link, most recent last.
    history: Vec<String>,
    /// The page drawn last frame.
    shown_page: Option<String>,
    /// The next page change is a Back, not a new visit.
    going_back: bool,
    /// The open page's example was copied (cleared when the page changes).
    copied: bool,
}

impl ApiReferencePanel {
    /// Asks for the keyboard focus in the search box on the next frame.
    pub fn focus_search(&mut self) {
        self.focus_search = true;
    }

    /// The pages Back returns to, most recent last.
    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }
}

/// What one frame of the panel asks for, applied after drawing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Edit {
    Query(String),
    Kind(Option<EntryKind>),
    Open(String),
    Back,
    FindText(String),
    FindNext,
    FindPrevious,
    FindClear,
    Copy,
    Close,
}

/// Opens the panel (the Help menu, the command palette), on page `page` when given. Returns
/// whether `page` names an entry (`true` when no page was given).
pub fn open(world: &mut World, page: Option<&str>) -> bool {
    ensure_index(world);
    let mut state = world.get_resource_or_insert_with(ApiReference::default);
    state.set_open(true);
    let found = page.is_none_or(|id| state.open_page(id));
    world
        .get_resource_or_insert_with(ApiReferencePanel::default)
        .focus_search();
    found
}

/// Opens the page that documents Inspector field `path` of `component` (the field context menu's
/// API reference item); the component's page when the field has none. Returns the page opened.
pub fn open_field(world: &mut World, component: &str, path: &str) -> Option<String> {
    let index = ensure_index(world);
    let page = crate::api_reference::field_page(&index, component, path)?;
    open(world, Some(&page));
    Some(page)
}

/// The localized name of a result group.
#[must_use]
pub fn kind_label(kind: EntryKind) -> String {
    match kind {
        EntryKind::AgentMethod => tr!("ed-api-reference-panel-kind-agent-method", "Agent methods"),
        EntryKind::Component => tr!("ed-api-reference-panel-kind-component", "Components"),
        EntryKind::Resource => tr!("ed-api-reference-panel-kind-resource", "Resources"),
        EntryKind::Type => tr!("ed-api-reference-panel-kind-type", "Types"),
        EntryKind::Field => tr!("ed-api-reference-panel-kind-field", "Fields"),
        EntryKind::Variant => tr!("ed-api-reference-panel-kind-variant", "Variants"),
        EntryKind::LuaFunction => tr!("ed-api-reference-panel-kind-lua-function", "Lua functions"),
        EntryKind::LuaField => tr!("ed-api-reference-panel-kind-lua-field", "Lua values"),
        EntryKind::LuaMethod => tr!("ed-api-reference-panel-kind-lua-method", "Lua methods"),
        EntryKind::LuaHook => tr!("ed-api-reference-panel-kind-lua-hook", "Lua hooks"),
    }
}

/// The localized text of a badge.
#[must_use]
pub fn badge_label(badge: Badge) -> String {
    match badge {
        Badge::Deprecated => tr!("ed-api-reference-panel-badge-deprecated", "Deprecated"),
        Badge::Experimental => tr!("ed-api-reference-panel-badge-experimental", "Experimental"),
    }
}

/// The find bar's localized match label (empty when hidden).
#[must_use]
pub fn find_label_text(label: FindLabel) -> String {
    match label {
        FindLabel::Hidden => String::new(),
        FindLabel::NoMatch => tr!("ed-api-reference-panel-find-none", "No matches"),
        FindLabel::Matches(count) => tr!(
            "ed-api-reference-panel-find-count",
            "{ $count } matches",
            count = count
        ),
        FindLabel::MatchOf { current, count } => tr!(
            "ed-api-reference-panel-find-of",
            "{ $current } of { $count }",
            current = current,
            count = count
        ),
    }
}

fn search_id() -> egui::Id {
    egui::Id::new("api-reference-search")
}

fn find_id() -> egui::Id {
    egui::Id::new("api-reference-find")
}

/// Draws the panel.
#[tracing::instrument(target = "regia_editor", skip_all, name = "api_reference_panel")]
pub fn api_reference_panel(ui: &mut egui::Ui, world: &mut World) {
    let index = ensure_index(world);
    let mut panel = world.remove_resource::<ApiReferencePanel>().unwrap_or_default();
    let accents = crate::theme::tokens(world).accents;
    let mut state = world.remove_resource::<ApiReference>().unwrap_or_default();
    if let Some(text) = state.take_copy() {
        ui.ctx().copy_text(text);
    }
    panel.note_page(state.page());
    panel.step_search(&index, state.query(), state.kind());

    let mut edits: Vec<Edit> = Vec::new();
    search_bar(ui, &mut panel, &state, &index, &mut edits);
    ui.weak(status_text(&panel, &state, &index));
    ui.separator();

    let width = ui.available_width();
    let height = ui.available_height().max(ui.spacing().interact_size.y * 4.0);
    if width >= TWO_COLUMN_WIDTH {
        let list_width = (width * 0.38).max(TWO_COLUMN_WIDTH * 0.38);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(list_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_size(egui::vec2(list_width, height));
                    result_list(ui, &mut panel, &state, &index, height, &mut edits);
                },
            );
            ui.separator();
            ui.vertical(|ui| page_view(ui, &mut panel, &state, &index, accents, &mut edits));
        });
    } else {
        let list_height = (height * 0.4).max(ui.spacing().interact_size.y * 3.0);
        result_list(ui, &mut panel, &state, &index, list_height, &mut edits);
        ui.separator();
        page_view(ui, &mut panel, &state, &index, accents, &mut edits);
    }

    // Ctrl+F while the panel holds the pointer or the search box: the find bar.
    let search_focused = ui.memory(|m| m.has_focus(search_id()));
    if (search_focused || ui.rect_contains_pointer(ui.min_rect()))
        && state.page_entry().is_some()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
    {
        panel.focus_find = true;
    }

    for edit in edits {
        panel.apply(&mut state, edit);
    }
    if let Some(text) = state.take_copy() {
        ui.ctx().copy_text(text);
    }
    if panel.runner.as_ref().is_some_and(|runner| !runner.is_done()) {
        ui.ctx().request_repaint();
    }
    world.insert_resource(state);
    world.insert_resource(panel);
}

impl ApiReferencePanel {
    /// Notices a page change (from the panel, an agent or the Inspector) for Back and the copied
    /// note.
    fn note_page(&mut self, page: Option<&str>) {
        if self.shown_page.as_deref() == page {
            return;
        }
        if !self.going_back
            && let Some(old) = self.shown_page.take()
        {
            self.history.push(old);
            if self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.going_back = false;
        self.shown_page = page.map(str::to_owned);
        self.copied = false;
    }

    /// Starts a new search when the query, kind filter or index changed, runs one bounded step and
    /// rebuilds the rows when the step found more.
    fn step_search(&mut self, index: &std::sync::Arc<ApiIndex>, query: &str, kind: Option<EntryKind>) {
        let key = (query.to_owned(), kind);
        let same_index = self
            .index
            .as_ref()
            .is_some_and(|w| w.ptr_eq(&std::sync::Arc::downgrade(index)));
        if !same_index || self.key.as_ref() != Some(&key) || self.runner.is_none() {
            self.runner = Some(SearchRunner::new(query, kind));
            self.key = Some(key);
            self.index = Some(std::sync::Arc::downgrade(index));
            self.rows_progress = usize::MAX;
            self.selected = None;
        }
        let Some(runner) = self.runner.as_mut() else {
            return;
        };
        if !runner.is_done() {
            runner.step(index, SEARCH_STEP_BUDGET);
        }
        if runner.progress() == self.rows_progress {
            return;
        }
        self.rows_progress = runner.progress();
        let results = runner.results(index);
        self.rows.clear();
        for group in &results.groups {
            self.rows.push(Row::Group {
                kind: group.kind,
                count: group.entries.len(),
            });
            self.rows.extend(group.entries.iter().copied().map(Row::Entry));
        }
        self.best = results.best;
        self.total = results.total;
        if self
            .selected
            .is_some_and(|selected| !self.rows.contains(&Row::Entry(selected)))
        {
            self.selected = None;
        }
    }

    /// Moves the selection `delta` results (skipping group headers), from the best match (or the
    /// first result) when nothing is selected.
    fn move_selection(&mut self, delta: isize) {
        let entries: Vec<usize> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Entry(entry) => Some(*entry),
                Row::Group { .. } => None,
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let at = self
            .selected
            .or(self.best)
            .and_then(|current| entries.iter().position(|&e| e == current));
        let next = match at {
            None if delta >= 0 => 0,
            None => entries.len() - 1,
            Some(at) => at.saturating_add_signed(delta).min(entries.len() - 1),
        };
        self.selected = Some(entries[next]);
        self.scroll_to_selected = true;
    }

    fn apply(&mut self, state: &mut ApiReference, edit: Edit) {
        match edit {
            Edit::Query(text) => {
                let kind = state.kind();
                state.set_query(&text, kind);
            }
            Edit::Kind(kind) => {
                let text = state.query().to_owned();
                state.set_query(&text, kind);
            }
            Edit::Open(id) => {
                state.open_page(&id);
            }
            Edit::Back => {
                if let Some(id) = self.history.pop() {
                    self.going_back = true;
                    if !state.open_page(&id) {
                        self.going_back = false;
                    }
                }
            }
            Edit::FindText(text) => {
                if text.is_empty() {
                    state.find.clear();
                } else {
                    let page = state.page_text();
                    state.find.set_text(&page, &text);
                    self.scroll_to_match = true;
                }
            }
            Edit::FindNext => {
                let page = state.page_text();
                state.find.next(&page);
                self.scroll_to_match = true;
            }
            Edit::FindPrevious => {
                let page = state.page_text();
                state.find.previous(&page);
                self.scroll_to_match = true;
            }
            Edit::FindClear => state.find.clear(),
            Edit::Copy => self.copied = state.copy_example(None).is_ok(),
            Edit::Close => state.set_open(false),
        }
    }
}

/// The search box and the kind filter.
fn search_bar(
    ui: &mut egui::Ui,
    panel: &mut ApiReferencePanel,
    state: &ApiReference,
    index: &ApiIndex,
    edits: &mut Vec<Edit>,
) {
    let focused = ui.memory(|m| m.has_focus(search_id()));
    // Up and Down move the result selection; taken before the text box sees them.
    let (down, up) = if focused {
        ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
            )
        })
    } else {
        (false, false)
    };
    if down {
        panel.move_selection(1);
    }
    if up {
        panel.move_selection(-1);
    }
    ui.horizontal(|ui| {
        let spoken = tr!("ed-api-reference-panel-search", "Search the API reference");
        let mut text = state.query().to_owned();
        let width = (ui.available_width() - ui.spacing().interact_size.x * 6.0)
            .max(ui.spacing().text_edit_width * 0.5);
        let response = ui.add(
            crate::controls::floor_singleline(ui, &mut text)
                .id(search_id())
                .hint_text(tr!(
                    "ed-api-reference-panel-search-hint",
                    "Search methods, types, Lua…"
                ))
                .desired_width(width),
        );
        let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &spoken);
        if std::mem::take(&mut panel.focus_search) {
            response.request_focus();
        }
        if response.changed() {
            edits.push(Edit::Query(text.clone()));
        }
        if response.lost_focus() {
            let (enter, escape) =
                ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
            if enter {
                if let Some(entry) = panel.selected.or(panel.best).or_else(|| panel.first_entry())
                    && let Some(entry) = index.at(entry)
                {
                    edits.push(Edit::Open(entry.id.clone()));
                }
                response.request_focus();
            } else if escape {
                if text.is_empty() {
                    edits.push(Edit::Close);
                } else {
                    edits.push(Edit::Query(String::new()));
                    response.request_focus();
                }
            }
        }
        let all = tr!("ed-api-reference-panel-kind-all", "All kinds");
        let shown = state.kind().map_or_else(|| all.clone(), kind_label);
        let mut kind = state.kind();
        let kind_name = tr!("ed-api-reference-panel-kind", "Kind");
        let combo = egui::ComboBox::from_label(kind_name.clone())
            .selected_text(shown)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut kind, None, all.as_str());
                for each in EntryKind::ALL {
                    if index.count(each) > 0 {
                        ui.selectable_value(&mut kind, Some(each), kind_label(each));
                    }
                }
            })
            .response;
        crate::a11y_audit::name(combo, egui::WidgetType::ComboBox, &kind_name);
        if kind != state.kind() {
            edits.push(Edit::Kind(kind));
        }
    });
}

impl ApiReferencePanel {
    fn first_entry(&self) -> Option<usize> {
        self.rows.iter().find_map(|row| match row {
            Row::Entry(entry) => Some(*entry),
            Row::Group { .. } => None,
        })
    }
}

/// The line under the search bar: the result count, the search progress or the index size.
fn status_text(panel: &ApiReferencePanel, state: &ApiReference, index: &ApiIndex) -> String {
    if let Some(runner) = &panel.runner
        && !runner.is_done()
    {
        return tr!(
            "ed-api-reference-panel-searching",
            "Searching… { $done } of { $all } entries",
            done = runner.progress(),
            all = index.len()
        );
    }
    if state.query().trim().is_empty() && state.kind().is_none() {
        tr!(
            "ed-api-reference-panel-entries",
            "{ $count } entries, built into the editor (works offline)",
            count = index.len()
        )
    } else {
        tr!(
            "ed-api-reference-panel-results",
            "{ $count } results",
            count = panel.total
        )
    }
}

/// The result list: group headers and entries, only the visible rows drawn.
fn result_list(
    ui: &mut egui::Ui,
    panel: &mut ApiReferencePanel,
    state: &ApiReference,
    index: &ApiIndex,
    height: f32,
    edits: &mut Vec<Edit>,
) {
    if panel.rows.is_empty() {
        if panel.runner.as_ref().is_some_and(SearchRunner::is_done) {
            ui.label(tr!(
                "ed-api-reference-panel-no-results",
                "Nothing matches the search."
            ));
        }
        return;
    }
    let row_height = ui.spacing().interact_size.y;
    let mut area = egui::ScrollArea::vertical()
        .id_salt("api-reference-results")
        .max_height(height)
        .auto_shrink([false, false]);
    if panel.scroll_to_selected {
        panel.scroll_to_selected = false;
        if let Some(at) = panel
            .selected
            .and_then(|selected| panel.rows.iter().position(|row| *row == Row::Entry(selected)))
        {
            let spacing = ui.spacing().item_spacing.y;
            let offset = (row_height + spacing) * at as f32 - height * 0.5;
            area = area.vertical_scroll_offset(offset.max(0.0));
        }
    }
    let page = state.page();
    area.show_rows(ui, row_height, panel.rows.len(), |ui, range| {
        for at in range {
            let Some(row) = panel.rows.get(at).copied() else {
                continue;
            };
            ui.horizontal(|ui| {
                ui.set_min_height(row_height);
                match row {
                    Row::Group { kind, count } => {
                        ui.strong(tr!(
                            "ed-api-reference-panel-group",
                            "{ $kind } ({ $count })",
                            kind = kind_label(kind),
                            count = count
                        ));
                    }
                    Row::Entry(entry_at) => {
                        let Some(entry) = index.at(entry_at) else {
                            return;
                        };
                        let selected = panel.selected == Some(entry_at) || page == Some(entry.id.as_str());
                        let response = ui.push_id(("api-reference-row", entry_at), |ui| {
                            action_selectable(ui, &API_REFERENCE_OPEN_ENTRY, &entry.name, selected)
                        });
                        if response.inner.clicked() {
                            panel.selected = Some(entry_at);
                            edits.push(Edit::Open(entry.id.clone()));
                        }
                        if let Some(badge) = entry.badge {
                            ui.weak(badge_label(badge));
                        }
                    }
                }
            });
        }
    });
}

/// The open page: Back, the find bar, then the entry.
fn page_view(
    ui: &mut egui::Ui,
    panel: &mut ApiReferencePanel,
    state: &ApiReference,
    index: &ApiIndex,
    accents: crate::theme::AccentTokens,
    edits: &mut Vec<Edit>,
) {
    let Some(entry) = state.page_entry() else {
        ui.label(tr!(
            "ed-api-reference-panel-no-page",
            "Pick a result to open its page. Enter in the search box opens the best match."
        ));
        return;
    };
    ui.horizontal(|ui| {
        let back = action_enabled(ui, !panel.history.is_empty(), &API_REFERENCE_BACK, None);
        if back.clicked() {
            edits.push(Edit::Back);
        }
        find_bar(ui, panel, state, edits);
    });
    ui.separator();
    let page_text = entry.page_text();
    let ranges = find_ranges(&page_text, state.find.text());
    let current = state.find.current_range(&page_text);
    egui::ScrollArea::vertical()
        .id_salt(("api-reference-page", entry.id.as_str()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            entry_header(ui, entry, index, accents, edits);
            let marks = Marks {
                ranges: &ranges,
                current: current.as_ref(),
                match_bg: accents.select.gamma_multiply(0.45),
                current_bg: accents.active,
            };
            let mut scroll = std::mem::take(&mut panel.scroll_to_match);
            for (section, start) in sections(entry) {
                let text = section.text(entry);
                let end = start + text.len();
                let job = marks.job(ui, &text, start, section.monospace());
                let response = if section == Section::Example {
                    example_block(ui, job, panel.copied, edits)
                } else {
                    ui.label(job)
                };
                if scroll
                    && current
                        .as_ref()
                        .is_some_and(|range| range.start >= start && range.start < end)
                {
                    response.scroll_to_me(Some(egui::Align::Center));
                    scroll = false;
                }
                ui.add_space(ui.spacing().item_spacing.y);
            }
            members(ui, entry, index, edits);
        });
}

/// The page's title line: name, kind, badges and the parent link.
fn entry_header(
    ui: &mut egui::Ui,
    entry: &ApiEntry,
    index: &ApiIndex,
    accents: crate::theme::AccentTokens,
    edits: &mut Vec<Edit>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.heading(entry.name.as_str());
        ui.weak(kind_label(entry.kind));
        if let Some(badge) = entry.badge {
            let color = match badge {
                Badge::Deprecated => accents.unsaved,
                Badge::Experimental => accents.select,
            };
            ui.label(egui::RichText::new(badge_label(badge)).strong().color(color));
        }
    });
    if let Some(parent) = entry.parent.as_deref().and_then(|id| index.get(id)) {
        ui.horizontal(|ui| {
            ui.weak(tr!("ed-api-reference-panel-member-of", "Member of"));
            let link = ui.push_id("api-reference-parent", |ui| {
                action_selectable(ui, &API_REFERENCE_OPEN_ENTRY, &parent.name, false)
            });
            if link.inner.clicked() {
                edits.push(Edit::Open(parent.id.clone()));
            }
        });
    }
}

/// The find bar: text, match label, Previous and Next.
fn find_bar(ui: &mut egui::Ui, panel: &mut ApiReferencePanel, state: &ApiReference, edits: &mut Vec<Edit>) {
    let spoken = tr!("ed-api-reference-panel-find", "Find in page");
    let mut text = state.find.text().to_owned();
    let response = ui.add(
        crate::controls::floor_singleline(ui, &mut text)
            .id(find_id())
            .hint_text(spoken.clone())
            .desired_width(ui.spacing().text_edit_width * 0.8),
    );
    let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &spoken);
    if std::mem::take(&mut panel.focus_find) {
        response.request_focus();
    }
    if response.changed() {
        edits.push(Edit::FindText(text.clone()));
    }
    if response.lost_focus() || response.has_focus() {
        let (enter, shift, escape) = ui.input(|i| {
            let shift = i.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. } if modifiers.shift
                )
            });
            (
                i.key_pressed(egui::Key::Enter),
                shift,
                i.key_pressed(egui::Key::Escape),
            )
        });
        if enter {
            edits.push(if shift { Edit::FindPrevious } else { Edit::FindNext });
            response.request_focus();
        } else if escape {
            edits.push(Edit::FindClear);
            panel.focus_search = true;
        }
    }
    let step = state.find.can_step();
    let previous = action_enabled(
        ui,
        step,
        &API_REFERENCE_FIND_PREVIOUS,
        Some("\u{2191}".to_owned()),
    );
    let previous = crate::a11y_audit::name(
        previous,
        egui::WidgetType::Button,
        &tr!("ed-api-reference-panel-find-previous", "Previous match"),
    );
    if previous.clicked() {
        edits.push(Edit::FindPrevious);
    }
    let next = action_enabled(ui, step, &API_REFERENCE_FIND_NEXT, Some("\u{2193}".to_owned()));
    let next = crate::a11y_audit::name(
        next,
        egui::WidgetType::Button,
        &tr!("ed-api-reference-panel-find-next", "Next match"),
    );
    if next.clicked() {
        edits.push(Edit::FindNext);
    }
    let label = find_label_text(state.find.label());
    if !label.is_empty() {
        ui.label(label);
    }
}

/// The example in a framed block with its Copy button.
fn example_block(
    ui: &mut egui::Ui,
    job: egui::text::LayoutJob,
    copied: bool,
    edits: &mut Vec<Edit>,
) -> egui::Response {
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-api-reference-panel-example", "Example"));
        let copy = action_enabled(ui, true, &API_REFERENCE_COPY, None);
        if copy.clicked() {
            edits.push(Edit::Copy);
        }
        if copied {
            ui.weak(tr!("ed-api-reference-panel-copied", "Copied to the clipboard"));
        }
    });
    egui::Frame::group(ui.style()).show(ui, |ui| ui.label(job)).inner
}

/// The page's member links.
fn members(ui: &mut egui::Ui, entry: &ApiEntry, index: &ApiIndex, edits: &mut Vec<Edit>) {
    if entry.members.is_empty() {
        return;
    }
    ui.strong(tr!(
        "ed-api-reference-panel-members",
        "Members ({ $count })",
        count = entry.members.len()
    ));
    for id in entry.members.iter().take(MAX_MEMBERS_SHOWN) {
        let Some(member) = index.get(id) else {
            continue;
        };
        ui.horizontal(|ui| {
            let link = ui.push_id(("api-reference-member", id.as_str()), |ui| {
                action_selectable(ui, &API_REFERENCE_OPEN_ENTRY, &member.name, false)
            });
            if link.inner.clicked() {
                edits.push(Edit::Open(member.id.clone()));
            }
            if !member.summary.is_empty() {
                ui.weak(first_line(&member.summary));
            }
        });
    }
    if entry.members.len() > MAX_MEMBERS_SHOWN {
        ui.weak(tr!(
            "ed-api-reference-panel-more-members",
            "and { $count } more (search for them by name)",
            count = entry.members.len() - MAX_MEMBERS_SHOWN
        ));
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

/// A part of the page text, in [`ApiEntry::page_text`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Signature,
    Summary,
    Details,
    Example,
}

impl Section {
    fn text(self, entry: &ApiEntry) -> String {
        match self {
            Section::Signature => entry.signature.clone(),
            Section::Summary => entry.summary.clone(),
            Section::Details => entry.details.join("\n"),
            Section::Example => entry.example.clone().unwrap_or_default(),
        }
    }

    fn monospace(self) -> bool {
        matches!(self, Section::Signature | Section::Example)
    }
}

/// The non-empty sections of `entry` with their byte offsets in its page text (the parts are
/// joined by a blank line, as [`ApiEntry::page_text`] joins them).
fn sections(entry: &ApiEntry) -> Vec<(Section, usize)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for section in [
        Section::Signature,
        Section::Summary,
        Section::Details,
        Section::Example,
    ] {
        let len = section.text(entry).len();
        if len == 0 {
            continue;
        }
        if !out.is_empty() {
            offset += 2;
        }
        out.push((section, offset));
        offset += len;
    }
    out
}

/// The find matches to paint over the page.
struct Marks<'a> {
    ranges: &'a [Range<usize>],
    current: Option<&'a Range<usize>>,
    match_bg: egui::Color32,
    current_bg: egui::Color32,
}

impl Marks<'_> {
    /// `text` (starting at byte `start` of the page text) laid out with its matches marked.
    fn job(&self, ui: &egui::Ui, text: &str, start: usize, monospace: bool) -> egui::text::LayoutJob {
        let style = if monospace {
            egui::TextStyle::Monospace
        } else {
            egui::TextStyle::Body
        };
        let font = style.resolve(ui.style());
        let color = ui.visuals().text_color();
        let plain = egui::TextFormat::simple(font.clone(), color);
        let mut job = egui::text::LayoutJob {
            wrap: egui::text::TextWrapping {
                max_width: ui.available_width(),
                ..Default::default()
            },
            ..Default::default()
        };
        let end = start + text.len();
        let mut at = 0;
        for range in self.ranges.iter().filter(|r| r.start < end && r.end > start) {
            let from = range.start.saturating_sub(start).max(at);
            let to = (range.end - start).min(text.len());
            if from > at {
                job.append(&text[at..from], 0.0, plain.clone());
            }
            let background = if self.current == Some(range) {
                self.current_bg
            } else {
                self.match_bg
            };
            let mut marked = plain.clone();
            marked.background = background;
            job.append(&text[from..to], 0.0, marked);
            at = to;
        }
        if at < text.len() {
            job.append(&text[at..], 0.0, plain);
        }
        job
    }
}

/// Opens or closes the dock tab as [`ApiReference::set_open`] asked, hands a queued example to
/// the clipboard, and keeps [`ApiReference::open`] true to the dock (a tab closed with its X).
/// `has_tab` reports whether the dock shows the panel; `open_tab` and `close_tab` change it.
pub fn sync_dock(
    ctx: &egui::Context,
    world: &mut World,
    has_tab: &mut dyn FnMut() -> bool,
    open_tab: &mut dyn FnMut(),
    close_tab: &mut dyn FnMut(),
) {
    let Some(mut state) = world.get_resource_mut::<ApiReference>() else {
        return;
    };
    let request = state.take_open_request();
    if let Some(text) = state.take_copy() {
        ctx.copy_text(text);
    }
    match request {
        Some(true) => {
            if !has_tab() {
                world
                    .get_resource_or_insert_with(ApiReferencePanel::default)
                    .focus_search();
            }
            open_tab();
        }
        Some(false) => close_tab(),
        None => {}
    }
    let open = has_tab();
    if let Some(mut state) = world.get_resource_mut::<ApiReference>()
        && state.open != open
    {
        state.open = open;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::canvas_keys::test_input::{frame, key, tab_to, text};
    use crate::command::UndoStack;

    const SIZE: [f32; 2] = [1400.0, 900.0];

    fn sample() -> Arc<ApiIndex> {
        let mut door = ApiEntry::new("type:game::Door", EntryKind::Component, "Door");
        door.signature = "struct game::Door".into();
        door.summary = "A door that opens.".into();
        door.members = vec!["type:game::Door.speed".into()];
        let mut speed = ApiEntry::new("type:game::Door.speed", EntryKind::Field, "speed");
        speed.parent = Some("type:game::Door".into());
        speed.signature = "speed: f32".into();
        speed.summary = "Opening speed; speed in meters per second.".into();
        speed.badge = Some(Badge::Deprecated);
        let mut spawn = ApiEntry::new("agent:world.spawn", EntryKind::AgentMethod, "world.spawn");
        spawn.signature = "world.spawn { components }".into();
        spawn.summary = "Spawns an entity.".into();
        spawn.example = Some("{\"method\":\"world.spawn\"}".into());
        spawn.badge = Some(Badge::Experimental);
        Arc::new(ApiIndex::from_entries(vec![door, speed, spawn]))
    }

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(UndoStack::default());
        let mut state = ApiReference::default();
        state.set_index(sample(), usize::MAX);
        world.insert_resource(state);
        world
    }

    /// A world whose index survives `ensure_index` (its type count matches the registry).
    fn pinned_world() -> World {
        let mut world = world();
        let types = world
            .get_resource_or_insert_with(regia_ecs::reflect::AppTypeRegistry::default)
            .read()
            .iter()
            .count();
        world.resource_mut::<ApiReference>().set_index(sample(), types);
        world
    }

    fn draw(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
        frame(ctx, SIZE, events, |ui| {
            egui::CentralPanel::default().show(ui, |ui| api_reference_panel(ui, world));
        })
    }

    #[test]
    fn hlp05_page_sections_match_the_page_text_offsets() {
        let index = sample();
        for entry in index.entries() {
            let page = entry.page_text();
            for (section, start) in sections(entry) {
                let text = section.text(entry);
                assert_eq!(&page[start..start + text.len()], text, "{} {section:?}", entry.id);
            }
        }
    }

    #[test]
    fn hlp05_keyboard_searches_opens_and_finds_at_two_scales() {
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = pinned_world();
            assert!(open(&mut world, None));
            draw(&ctx, &mut world, vec![]);
            draw(&ctx, &mut world, vec![]);
            assert!(
                ctx.memory(|m| m.has_focus(search_id())),
                "the search box takes focus on open"
            );
            draw(&ctx, &mut world, vec![text("spe")]);
            draw(&ctx, &mut world, vec![]);
            assert_eq!(world.resource::<ApiReference>().query(), "spe");
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            );
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            );
            draw(&ctx, &mut world, vec![]);
            assert_eq!(
                world.resource::<ApiReference>().page(),
                Some("type:game::Door.speed")
            );
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::F, egui::Modifiers::COMMAND)],
            );
            draw(&ctx, &mut world, vec![]);
            assert!(
                ctx.memory(|m| m.has_focus(find_id())),
                "Ctrl+F reaches the find bar"
            );
            draw(&ctx, &mut world, vec![text("speed")]);
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            );
            draw(&ctx, &mut world, vec![]);
            let find = world.resource::<ApiReference>().find.clone();
            assert_eq!(
                (find.count(), find.current()),
                (3, 2),
                "typing goes to 1 of 3, Enter to 2"
            );
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Enter, egui::Modifiers::SHIFT)],
            );
            draw(&ctx, &mut world, vec![]);
            assert_eq!(world.resource::<ApiReference>().find.current(), 1);
            let tree = draw(&ctx, &mut world, vec![]);
            // egui puts a label's text on the AccessKit node's value.
            let labels: Vec<String> = tree
                .nodes
                .iter()
                .filter(|(_, n)| n.role() == egui::accesskit::Role::Label)
                .filter_map(|(_, n)| n.value().map(str::to_string))
                .collect();
            assert!(labels.iter().any(|l| l == "1 of 3"), "{labels:?}");
            // Escape empties the find text and goes back to the search box.
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            );
            draw(&ctx, &mut world, vec![]);
            assert_eq!(world.resource::<ApiReference>().find.text(), "");
            assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        }
    }

    #[test]
    fn hlp05_every_control_is_named_and_tab_reachable_at_two_scales() {
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = pinned_world();
            // Open a parent page first so Back is enabled and part of the Tab order.
            open(&mut world, Some("type:game::Door"));
            draw(&ctx, &mut world, vec![]);
            world
                .resource_mut::<ApiReference>()
                .open_page("type:game::Door.speed");
            draw(&ctx, &mut world, vec![]);
            let page_text = world.resource::<ApiReference>().page_text();
            world
                .resource_mut::<ApiReference>()
                .find
                .set_text(&page_text, "speed");
            let mut paint = |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| api_reference_panel(ui, &mut world));
            };
            frame(&ctx, SIZE, vec![], &mut paint);
            for name in [
                "Kind",
                "Back",
                "Find in page",
                "Previous match",
                "Next match",
                "Door",
            ] {
                tab_to(&ctx, SIZE, name, false, 24, &mut paint);
            }
        }
    }

    #[test]
    fn hlp05_back_returns_through_followed_links() {
        let ctx = egui::Context::default();
        let mut world = pinned_world();
        open(&mut world, Some("type:game::Door.speed"));
        draw(&ctx, &mut world, vec![]);
        world.resource_mut::<ApiReference>().open_page("type:game::Door");
        draw(&ctx, &mut world, vec![]);
        assert_eq!(
            world.resource::<ApiReferencePanel>().history(),
            ["type:game::Door.speed"]
        );
        let mut paint = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| api_reference_panel(ui, &mut world));
        };
        tab_to(&ctx, SIZE, "Back", false, 24, &mut paint);
        frame(
            &ctx,
            SIZE,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut paint,
        );
        frame(&ctx, SIZE, vec![], &mut paint);
        assert_eq!(
            world.resource::<ApiReference>().page(),
            Some("type:game::Door.speed")
        );
        assert!(world.resource::<ApiReferencePanel>().history().is_empty());
    }

    #[test]
    fn hlp05_copy_reaches_the_clipboard() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut world = pinned_world();
        open(&mut world, Some("agent:world.spawn"));
        let mut paint = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| api_reference_panel(ui, &mut world));
        };
        frame(&ctx, SIZE, vec![], &mut paint);
        tab_to(&ctx, SIZE, "Copy example", false, 24, &mut paint);
        let mut copied = Vec::new();
        for events in [vec![key(egui::Key::Enter, egui::Modifiers::NONE)], vec![]] {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE.into())),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| paint(ui));
            out.textures_delta.clear();
            copied.extend(out.platform_output.commands.into_iter().filter_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text),
                _ => None,
            }));
        }
        assert_eq!(copied, ["{\"method\":\"world.spawn\"}"]);
    }

    #[test]
    fn hlp05_dock_sync_opens_closes_and_tracks_the_tab() {
        let ctx = egui::Context::default();
        let mut world = world();
        let tab = std::cell::Cell::new(false);
        let sync = |world: &mut World| {
            sync_dock(&ctx, world, &mut || tab.get(), &mut || tab.set(true), &mut || {
                tab.set(false)
            });
        };
        world.resource_mut::<ApiReference>().set_open(true);
        sync(&mut world);
        assert!(tab.get());
        assert!(world.resource::<ApiReferencePanel>().focus_search);
        // The tab's X: the state follows the dock.
        tab.set(false);
        sync(&mut world);
        assert!(!world.resource::<ApiReference>().open);
        world.resource_mut::<ApiReference>().set_open(true);
        sync(&mut world);
        world.resource_mut::<ApiReference>().set_open(false);
        sync(&mut world);
        assert!(!tab.get());
        assert!(!world.resource::<ApiReference>().open);
    }

    #[test]
    fn hlp05_marks_split_matches_across_sections() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let page = "speed: f32\n\nOpening speed";
            let ranges = find_ranges(page, "speed");
            let marks = Marks {
                ranges: &ranges,
                current: ranges.get(1),
                match_bg: egui::Color32::RED,
                current_bg: egui::Color32::GREEN,
            };
            let job = marks.job(ui, "Opening speed", 12, false);
            let backgrounds: Vec<_> = job
                .sections
                .iter()
                .map(|s| {
                    (
                        &job.text[s.byte_range.start.0..s.byte_range.end.0],
                        s.format.background,
                    )
                })
                .collect();
            assert_eq!(
                backgrounds,
                [
                    ("Opening ", egui::Color32::TRANSPARENT),
                    ("speed", egui::Color32::GREEN)
                ]
            );
        });
        out.textures_delta.clear();
    }

    #[test]
    fn hlp05_palette_context_help_groups_badges_and_escape_close_work_offline() {
        let ctx = egui::Context::default();
        let mut world = pinned_world();
        assert_eq!(
            crate::command_palette::run(&mut world, "help.api_reference").as_deref(),
            Some("API reference")
        );
        assert!(world.resource::<ApiReference>().open);
        assert_eq!(
            world.resource_mut::<ApiReference>().take_open_request(),
            Some(true)
        );

        let label_values = |tree: &egui::accesskit::TreeUpdate| -> Vec<String> {
            tree.nodes
                .iter()
                .filter(|(_, n)| n.role() == egui::accesskit::Role::Label)
                .filter_map(|(_, n)| n.value().map(str::to_string))
                .collect()
        };

        // Grouped results appear with counts.
        let tree = draw(&ctx, &mut world, vec![]);
        let shown = label_values(&tree);
        assert!(shown.iter().any(|l| l == "Agent methods (1)"), "{shown:?}");
        assert!(shown.iter().any(|l| l == "Components (1)"), "{shown:?}");
        assert!(shown.iter().any(|l| l == "Fields (1)"), "{shown:?}");

        // Context help opens the field page and shows its Deprecated badge.
        assert_eq!(
            open_field(&mut world, "Door", "speed").as_deref(),
            Some("type:game::Door.speed")
        );
        let tree = draw(&ctx, &mut world, vec![]);
        let shown = label_values(&tree);
        assert!(shown.iter().any(|l| l == "Deprecated"), "{shown:?}");

        // Experimental badge appears on an experimental entry.
        assert!(open(&mut world, Some("agent:world.spawn")));
        let tree = draw(&ctx, &mut world, vec![]);
        let shown = label_values(&tree);
        assert!(shown.iter().any(|l| l == "Experimental"), "{shown:?}");

        // Escape in an empty search box requests closing the panel.
        draw(&ctx, &mut world, vec![]);
        assert!(ctx.memory(|m| m.has_focus(search_id())));
        draw(
            &ctx,
            &mut world,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(!world.resource::<ApiReference>().open);
        assert_eq!(
            world.resource_mut::<ApiReference>().take_open_request(),
            Some(false)
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }
}
