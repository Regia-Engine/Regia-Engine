// SPDX-License-Identifier: MPL-2.0
//! The Settings window (`docs/specs/19-editor.md` § 2 "Editor Preferences", ADR-2321, ADR-7767): the
//! Preferences tab (the typed settings of [`crate::editor_prefs`] with changed values marked, Reset
//! per key and per category, Export and Import), the Keymap tab of [`crate::editor_keymap`] (rebind,
//! scope, clear, conflicts, presets, "Press a key…" search, the keyboard map, import and export) and
//! the Project Settings tab (the `Regia.toml` keys). One search box serves all three tabs.
//!
//! Every control edits the same world resources the agent methods edit, and the shell writes the
//! files when they change, so the panel has no Save button. Every control is a focusable egui
//! widget (Tab moves, Enter or Space activates); colors come from the theme tokens.

use std::path::PathBuf;

use regia_ecs::prelude::*;

use crate::command_palette::{COMMANDS, CommandKeymap, KeyChord};
use crate::editor_keymap::{
    ChordCapture, ImportMode, KEYBOARD_ROWS, KeyState, KeymapStore, ShortcutScope, apply_preset,
    builtin_scope, conflicts, import_keymap, key_states, keymap_to_text, list_presets, lookup, presets_dir,
    save_preset,
};
use crate::editor_prefs::{EditorConfigPaths, EditorPreferences, PrefKind, PrefTier, PrefValue, PrefsStore};
use crate::project_settings_ext::{ProjectSettingRow, search_rows};

/// The panel's UI state.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct PrefsPanelState {
    /// The search text (shared by the three tabs).
    pub query: String,
    /// Whether the Keymap tab shows (else Preferences), unless [`Self::project_tab`].
    pub keymap_tab: bool,
    /// Whether the Project Settings tab shows (ADR-7767).
    pub project_tab: bool,
    /// Whether the Theme tab shows (wins over `keymap_tab`; ADR-7838).
    pub theme_tab: bool,
    /// The status line of the last action.
    pub status: String,
    /// The chord the Keymap tab lists the commands of ("Press a key…" or a keyboard map key).
    pub chord_filter: Option<KeyChord>,
    /// Whether the keyboard map shows.
    pub show_keyboard: bool,
    /// The keyboard map's modifier layer: Ctrl, Shift, Alt.
    pub map_modifiers: [bool; 3],
    /// The name typed for Save preset.
    pub preset_name: String,
    /// Whether Import replaces (else merges), for both the preferences and the keymap.
    pub import_replace: bool,
    /// The `Regia.toml` rows, read once per project (Reload reads again).
    pub project_rows: Vec<ProjectSettingRow>,
    /// The project the rows were read for.
    pub project_loaded_for: Option<PathBuf>,
    /// Why the manifest could not be read.
    pub project_error: Option<String>,
    /// The keymap presets, listed when the Keymap tab first draws and after a save.
    pub presets: Option<Vec<crate::editor_keymap::KeymapPreset>>,
    /// Whether the Preferences tab lists the advanced settings too (ADR-13317); a search lists
    /// every match either way. View state: not saved and not on the undo stack.
    pub show_advanced: bool,
    /// The identity key (`project.name` or `project.id`) whose Revert waits for a confirmation;
    /// view state, not on the undo stack.
    pub identity_confirm: Option<String>,
}

impl PrefsPanelState {
    /// The project rows for `root`, reading the manifest when the project changed (not per frame).
    fn refresh_project(&mut self, root: Option<PathBuf>) {
        if self.project_loaded_for == root {
            return;
        }
        self.project_rows.clear();
        self.project_error = None;
        self.identity_confirm = None;
        if let Some(root) = &root {
            match crate::project_settings_ext::search_project_settings(root, "") {
                Ok(rows) => self.project_rows = rows,
                Err(err) => self.project_error = Some(err),
            }
        }
        self.project_loaded_for = root;
    }

    /// The tab that shows: `settings`, `keymap`, `theme` or `project`.
    #[must_use]
    pub fn tab_name(&self) -> &'static str {
        if self.project_tab {
            "project"
        } else if self.theme_tab {
            "theme"
        } else if self.keymap_tab {
            "keymap"
        } else {
            "settings"
        }
    }

    /// Shows the tab `name` (`settings`, `keymap`, `theme` or `project`). Returns whether the name
    /// is one of those.
    pub fn set_tab(&mut self, name: &str) -> bool {
        let (keymap, theme, project) = match name {
            "settings" => (false, false, false),
            "keymap" => (true, false, false),
            "theme" => (false, true, false),
            "project" => (false, false, true),
            _ => return false,
        };
        (self.keymap_tab, self.theme_tab, self.project_tab) = (keymap, theme, project);
        true
    }
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

/// Draws the Settings window's tab.
#[tracing::instrument(target = "regia_editor", skip_all, name = "preferences_panel")]
pub fn preferences_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut state = world.remove_resource::<PrefsPanelState>().unwrap_or_default();
    state.refresh_project(project_root(world));
    ui.horizontal(|ui| {
        for (name, label) in [
            ("settings", tr!("ed-prefs-panel-tab-preferences", "Preferences")),
            ("keymap", tr!("ed-prefs-panel-tab-keymap", "Keymap")),
            ("theme", tr!("ed-prefs-panel-tab-theme", "Theme")),
            (
                "project",
                tr!("ed-prefs-panel-tab-project-settings", "Project Settings"),
            ),
        ] {
            if ui.selectable_label(state.tab_name() == name, label).clicked() {
                state.set_tab(name);
            }
        }
        ui.separator();
        let search = ui.add(
            crate::controls::floor_singleline(ui, &mut state.query)
                .hint_text(tr!(
                    "ed-prefs-panel-search-preferences-shortcuts-and-project",
                    "Search preferences, shortcuts and project settings"
                ))
                .desired_width(260.0),
        );
        crate::a11y_audit::name(
            search,
            egui::WidgetType::TextEdit,
            &tr!("ed-prefs-panel-search-preferences", "Search preferences"),
        );
    });
    ui.separator();
    if state.project_tab {
        project_tab(ui, world, &mut state);
    } else if state.theme_tab {
        theme_tab(ui, world, &mut state);
    } else if state.keymap_tab {
        keymap_tab(ui, world, &mut state);
    } else {
        settings_tab(ui, world, &mut state);
    }
    if !state.status.is_empty() {
        ui.separator();
        ui.weak(&state.status);
    }
    world.insert_resource(state);
}

/// The other tab's matches for the shared search, with a button to switch to it.
fn other_matches(ui: &mut egui::Ui, state: &mut PrefsPanelState) {
    if state.query.trim().is_empty() {
        return;
    }
    let project = search_rows(&state.project_rows, &state.query).len();
    let prefs = EditorPreferences::search(&state.query).len();
    ui.horizontal(|ui| {
        if state.project_tab {
            ui.weak(tr!(
                "ed-prefs-panel-matching-preferences",
                "{ $prefs } matching preferences",
                prefs = prefs
            ));
            if prefs > 0
                && ui
                    .add(crate::controls::floor_button(
                        ui,
                        tr!("ed-prefs-panel-show-preferences", "Show preferences"),
                    ))
                    .clicked()
            {
                state.project_tab = false;
                state.keymap_tab = false;
            }
        } else {
            ui.weak(tr!(
                "ed-prefs-panel-matching-project-settings",
                "{ $project } matching project settings",
                project = project
            ));
            if project > 0
                && ui
                    .add(crate::controls::floor_button(
                        ui,
                        tr!("ed-prefs-panel-show-project-settings", "Show project settings"),
                    ))
                    .clicked()
            {
                state.project_tab = true;
            }
        }
    });
}

fn settings_tab(ui: &mut egui::Ui, world: &mut World, state: &mut PrefsPanelState) {
    let mut prefs = world
        .get_resource_or_insert_with(EditorPreferences::default)
        .clone();
    let before = prefs.generation();
    let store = world.get_resource::<PrefsStore>().cloned().unwrap_or_default();
    if let Some(reason) = &store.read_only {
        ui.colored_label(
            crate::theme::ui_tokens(ui.ctx()).warn,
            tr!(
                "ed-prefs-panel-not-saved",
                "Not saved: { $reason }",
                reason = reason
            ),
        );
    }
    for line in &store.diagnostics {
        ui.weak(line);
    }
    other_matches(ui, state);
    ui.horizontal(|ui| {
        let label = tr!("ed-prefs-panel-show-advanced", "Show advanced");
        crate::a11y_audit::bare_checkbox(ui, &mut state.show_advanced, &label);
        ui.label(label);
    });
    let os = crate::os_accessibility::current(world);
    let rows = EditorPreferences::listed(&state.query, state.show_advanced);
    if rows.is_empty() {
        ui.weak(tr!(
            "ed-prefs-panel-no-preference-matches",
            "No preference matches"
        ));
    }
    egui::ScrollArea::vertical().show(ui, |ui| {
        let mut category = "";
        for def in rows {
            if def.category != category {
                category = def.category;
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong(def.category_text());
                    let changed = crate::editor_prefs::PREFS
                        .iter()
                        .any(|d| d.category == category && !prefs.is_default(d.key));
                    if changed
                        && ui
                            .add(crate::controls::floor_button(
                                ui,
                                tr!("ed-prefs-panel-reset-category", "Reset category"),
                            ))
                            .clicked()
                    {
                        match prefs.reset_category(category) {
                            Ok(keys) => state.status = format!("{category}: {} reset", keys.len()),
                            Err(err) => state.status = err.to_string(),
                        }
                    }
                });
            }
            ui.horizontal(|ui| {
                let value = crate::os_accessibility::effective(&prefs, &os, def.key)
                    .unwrap_or_else(|| def.default.value());
                let mut next = None;
                let tip = crate::tooltips::RichTooltip::for_pref(def);
                // A changed value: a dot and a bold label (ADR-7767).
                let label = if prefs.is_default(def.key) {
                    ui.label(def.label_text())
                } else {
                    ui.strong(format!("● {}", def.label_text()))
                };
                crate::tooltips::attach(label, &tip);
                // Every advanced row identifies its tier, including when the toggle lists both tiers.
                if def.tier == PrefTier::Advanced {
                    ui.weak(tr!("ed-prefs-panel-advanced-badge", "advanced"));
                }
                match (def.kind, value) {
                    (PrefKind::Bool, PrefValue::Bool(mut b)) => {
                        if crate::a11y_audit::bare_checkbox(ui, &mut b, &def.label_text()).changed() {
                            next = Some(PrefValue::Bool(b));
                        }
                    }
                    (PrefKind::Int { min, max }, PrefValue::Int(mut i)) => {
                        let r = ui.add(egui::DragValue::new(&mut i).range(min..=max));
                        if crate::a11y_audit::name(r, egui::WidgetType::DragValue, &def.label_text())
                            .changed()
                        {
                            next = Some(PrefValue::Int(i));
                        }
                    }
                    (PrefKind::Float { min, max }, PrefValue::Float(mut f)) => {
                        let r = ui.add(egui::DragValue::new(&mut f).range(min..=max).speed(0.05));
                        if crate::a11y_audit::name(r, egui::WidgetType::DragValue, &def.label_text())
                            .changed()
                        {
                            next = Some(PrefValue::Float(f));
                        }
                    }
                    (PrefKind::Choice(choices), PrefValue::Text(t)) => {
                        let combo = egui::ComboBox::from_id_salt(("pref", def.key))
                            .selected_text(crate::window_session::choice_label(def.key, &t))
                            .show_ui(ui, |ui| {
                                for c in choices {
                                    if ui
                                        .selectable_label(
                                            t == *c,
                                            crate::window_session::choice_label(def.key, c),
                                        )
                                        .clicked()
                                    {
                                        next = Some(PrefValue::Text((*c).to_owned()));
                                    }
                                }
                            });
                        crate::a11y_audit::name(
                            combo.response,
                            egui::WidgetType::ComboBox,
                            &def.label_text(),
                        );
                    }
                    (PrefKind::Text { .. }, PrefValue::Text(t))
                        if def.key == crate::l10n::runtime::LANGUAGE_PREF =>
                    {
                        let tests =
                            prefs.get(crate::l10n::runtime::TEST_LOCALES_PREF) == Some(PrefValue::Bool(true));
                        next = language_picker(ui, "pref", &t, tests, &def.label_text()).map(PrefValue::Text);
                    }
                    (PrefKind::Text { .. }, PrefValue::Text(mut t)) => {
                        let r = ui.add(crate::controls::floor_text_line(ui, &mut t));
                        if crate::a11y_audit::name(r, egui::WidgetType::TextEdit, &def.label_text()).changed()
                        {
                            next = Some(PrefValue::Text(t));
                        }
                    }
                    _ => {
                        ui.weak(tr!("ed-prefs-panel-unexpected-value", "(unexpected value)"));
                    }
                }
                if def.key == "window.fixed_monitor"
                    && let Some(inventory) = world.get_resource::<crate::window_session::AvailableMonitors>()
                {
                    let names = inventory
                        .monitors
                        .iter()
                        .filter_map(|monitor| monitor.name.as_deref())
                        .collect::<Vec<_>>()
                        .join(", ");
                    if !names.is_empty() {
                        ui.weak(tr!(
                            "ed-prefs-panel-available-displays",
                            "Available displays: { $names }",
                            names = names
                        ));
                    }
                }
                if let Some(value) = next
                    && let Err(err) = prefs.set(def.key, &value)
                {
                    state.status = err.to_string();
                }
                if !prefs.is_default(def.key)
                    && ui
                        .add(crate::controls::floor_button(
                            ui,
                            tr!("ed-prefs-panel-reset", "Reset"),
                        ))
                        .clicked()
                {
                    let _ = prefs.reset(def.key);
                }
                if crate::os_accessibility::source(&prefs, &os, def.key)
                    == crate::os_accessibility::PrefSource::Os
                {
                    ui.weak(tr!("ed-prefs-panel-follows-system", "follows the system"));
                }
            });
        }
    });
    ui.separator();
    ui.horizontal(|ui| {
        if ui
            .button(tr!(
                "ed-prefs-panel-reset-all-to-defaults",
                "Reset all to defaults"
            ))
            .clicked()
        {
            let n = prefs.reset_all();
            state.status = format!("{n} preferences reset");
        }
        if ui
            .button(tr!("ed-prefs-panel-export-preferences", "Export preferences…"))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Preferences", &["ron"])
                .set_file_name("my.prefs.ron")
                .save_file()
        {
            state.status = match crate::level_io::write_atomic(&path, prefs.to_text().as_bytes()) {
                Ok(()) => format!("exported to {}", path.display()),
                Err(err) => format!("export failed: {err}"),
            };
        }
        if ui
            .button(tr!("ed-prefs-panel-import-preferences", "Import preferences…"))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Preferences", &["ron"])
                .pick_file()
        {
            let mode = import_mode(state.import_replace);
            match regia_core::regular_file::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| prefs.import(&text, mode, true).map_err(|e| e.to_string()))
            {
                Ok(report) => {
                    state.status = format!(
                        "imported {} preferences ({} changed, {} problems)",
                        report.applied.len(),
                        report.changed.len(),
                        report.diagnostics.len()
                    );
                    prefs = report.prefs;
                }
                Err(err) => state.status = format!("import failed: {err}"),
            }
        }
        import_replace_toggle(ui, state);
    });
    if prefs.generation() != before {
        world.insert_resource(prefs);
    }
    // Typed user settings of extensions, under each extension's name (ADR-7791).
    crate::extension::settings::settings_section(
        ui,
        world,
        crate::extension::settings::SettingScope::User,
        &state.query,
    );
}

/// The choices of the language picker (spec 126 § 7.4): `system`, then every loaded language by
/// its own name; the test locales only when `appearance.language_test_locales` is on (§ 8). Each
/// pair is the stored value and the label.
#[must_use]
pub fn language_choices(tests: bool) -> Vec<(String, String)> {
    let system = crate::l10n::with(|state| state.system_language());
    let mut out = vec![(
        crate::l10n::runtime::SYSTEM_LANGUAGE.to_owned(),
        tr!(
            "ed-prefs-panel-language-system",
            "System ({ $language })",
            language = system
        ),
    )];
    let entries = crate::l10n::with(|state| state.available());
    for entry in entries {
        if !tests && crate::l10n::runtime::TEST_LOCALES.contains(&entry.tag.as_str()) {
            continue;
        }
        let label = if entry.name == entry.tag {
            entry.tag.clone()
        } else {
            format!("{} ({})", entry.name, entry.tag)
        };
        out.push((entry.tag, label));
    }
    out
}

/// The language preference as a combo box over the loaded languages (spec 126 § 7.4). Returns the
/// chosen value when it changed. A value no longer loaded (a removed override) still shows as the
/// selection so the row never hides what the settings file holds. `salt` keeps the combo box's id
/// apart from another picker drawn in the same frame (the project browser's quick settings).
pub(crate) fn language_picker(
    ui: &mut egui::Ui,
    salt: &str,
    current: &str,
    tests: bool,
    name: &str,
) -> Option<String> {
    let choices = language_choices(tests);
    let selected = choices
        .iter()
        .find(|(value, _)| value.eq_ignore_ascii_case(current))
        .map_or_else(|| current.to_owned(), |(_, label)| label.clone());
    let mut next = None;
    let combo = egui::ComboBox::from_id_salt((salt, crate::l10n::runtime::LANGUAGE_PREF))
        .selected_text(selected)
        .show_ui(ui, |ui| {
            for (value, label) in &choices {
                let on = value.eq_ignore_ascii_case(current);
                if ui.selectable_label(on, label).clicked() && !on {
                    next = Some(value.clone());
                }
            }
        });
    crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, name);
    next
}

/// The "Import replaces" switch, drawn beside both tabs' Import buttons (one setting for both).
fn import_replace_toggle(ui: &mut egui::Ui, state: &mut PrefsPanelState) {
    crate::a11y_audit::bare_checkbox(
        ui,
        &mut state.import_replace,
        &tr!("ed-prefs-panel-import-replaces", "Import replaces"),
    );
    ui.label(tr!("ed-prefs-panel-import-replaces", "Import replaces"));
}

fn import_mode(replace: bool) -> ImportMode {
    if replace {
        ImportMode::Replace
    } else {
        ImportMode::Merge
    }
}

fn keymap_tab(ui: &mut egui::Ui, world: &mut World, state: &mut PrefsPanelState) {
    // A chord captured by the palette's key handler since the last frame.
    let mut capture = world.get_resource::<ChordCapture>().copied().unwrap_or_default();
    if let Some(chord) = capture.captured.take() {
        state.chord_filter = Some(chord);
        world.insert_resource(capture);
    }
    presets_row(ui, world, state);
    let mut keymap = world.get_resource_or_insert_with(CommandKeymap::default).clone();
    let original = keymap.clone();
    let store = world.get_resource::<KeymapStore>().cloned().unwrap_or_default();
    if let Some(reason) = &store.read_only {
        ui.colored_label(
            crate::theme::ui_tokens(ui.ctx()).warn,
            tr!(
                "ed-prefs-panel-not-saved",
                "Not saved: { $reason }",
                reason = reason
            ),
        );
    }
    for line in &store.problems {
        ui.weak(line);
    }
    ui.horizontal(|ui| {
        let text = if capture.active {
            tr!(
                "ed-prefs-panel-press-a-key-escape-cancels",
                "Press a key… (Escape cancels)"
            )
        } else {
            tr!("ed-prefs-panel-press-a-key", "Press a key…")
        };
        let response = ui.button(text).on_hover_text(tr!(
            "ed-prefs-panel-find-every-command-a-key",
            "Find every command a key chord runs, in any scope"
        ));
        if capture.active {
            let listening = tr!(
                "ed-prefs-panel-listening-for-a-shortcut",
                "Listening for a shortcut. Press Escape to leave without changing the binding."
            );
            response.ctx.accesskit_node_builder(response.id, |node| {
                node.set_description(listening);
            });
        }
        let frame = ui.ctx().cumulative_frame_nr();
        if response.clicked() {
            world.insert_resource(ChordCapture {
                active: true,
                captured: None,
                armed_frame: frame,
            });
            response.request_focus();
        } else if capture.active {
            // Keep the capture alive while this tab draws it, and hold the keyboard focus so the
            // window's own Escape (close the editor) leaves the press to the capture.
            capture.armed_frame = frame;
            world.insert_resource(capture);
            response.request_focus();
        }
        if ui
            .selectable_label(
                state.show_keyboard,
                tr!("ed-prefs-panel-keyboard-map", "Keyboard map"),
            )
            .clicked()
        {
            state.show_keyboard = !state.show_keyboard;
        }
        if let Some(chord) = state.chord_filter {
            ui.label(tr!(
                "ed-prefs-panel-showing",
                "Showing { $n }",
                n = crate::os_input::host_shortcut(&chord.label())
            ));
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-prefs-panel-clear", "Clear"),
                ))
                .clicked()
            {
                state.chord_filter = None;
            }
        }
    });
    if state.show_keyboard {
        keyboard_map(ui, &keymap, state);
    }
    if let Some(chord) = state.chord_filter {
        let found = lookup(&keymap, chord);
        if found.uses.is_empty() && found.fixed.is_empty() {
            ui.weak(tr!(
                "ed-prefs-panel-no-command-uses",
                "No command uses { $n }",
                n = crate::os_input::host_shortcut(&found.keys)
            ));
        }
        for u in &found.uses {
            ui.label(format!(
                "{}: {} ({}{})",
                crate::os_input::host_shortcut(&found.keys),
                u.title,
                u.scope.label(),
                if u.user { ", your shortcut" } else { ", built-in" }
            ));
        }
        for f in &found.fixed {
            ui.weak(tr!(
                "ed-prefs-panel-fixed",
                "{ $n }: { $f } (fixed)",
                n = crate::os_input::host_shortcut(&found.keys),
                f = f
            ));
        }
        if found.conflict {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).warn,
                tr!("ed-prefs-panel-these-uses-collide", "These uses collide"),
            );
        }
        ui.separator();
    }
    let query = state.query.trim().to_lowercase();
    egui::ScrollArea::vertical().show(ui, |ui| {
        egui::Grid::new("prefs_keymap")
            .num_columns(6)
            .striped(true)
            .show(ui, |ui| {
                for def in COMMANDS.iter() {
                    let text = format!("{}: {} {}", def.category, def.title, def.id).to_lowercase();
                    if !query.is_empty() && !text.contains(&query) {
                        continue;
                    }
                    let tip = crate::tooltips::RichTooltip::for_command(def, &keymap);
                    crate::tooltips::attach(ui.label(format!("{}: {}", def.category_text(), def.title_text())), &tip);
                    let shown = if keymap.recording == Some(def.id) {
                        "press a key (Esc clears)".to_owned()
                    } else {
                        // Mac glyphs on macOS (ADR-10152).
                        crate::letter_keys::command_shortcut(&keymap, def)
                    };
                    let user = keymap.bindings.get(def.id).copied();
                    if user.is_some() {
                        ui.strong(shown);
                    } else {
                        ui.label(shown);
                    }
                    match user {
                        Some(chord) => {
                            let current = keymap.scope_of(def.id);
                            let mut picked = None;
                            let combo = egui::ComboBox::from_id_salt(("scope", def.id))
                                .selected_text(current.label())
                                .show_ui(ui, |ui| {
                                    for scope in ShortcutScope::ALL {
                                        if ui.selectable_label(scope == current, scope.label()).clicked() {
                                            picked = Some(scope);
                                        }
                                    }
                                });
                            crate::a11y_audit::name(
                                combo.response,
                                egui::WidgetType::ComboBox,
                                &tr!("ed-prefs-panel-scope-of", "Scope of { $title }", title = def.title_text()),
                            );
                            if let Some(scope) = picked.filter(|s| *s != current)
                                && let Err(err) = keymap.bind_in(def.id, chord, scope)
                            {
                                state.status = match err {
                                    crate::command_palette::BindError::SafetyKey => format!(
                                        "shortcut_safety_key: {} stays global (stop play, save, undo and redo)",
                                        chord.label()
                                    ),
                                    other => format!("{}: {other:?}", def.id),
                                };
                            }
                        }
                        None => {
                            ui.weak(builtin_scope(def.id).label());
                        }
                    }
                    if ui.add(crate::controls::floor_button(ui, tr!("ed-prefs-panel-set", "Set…"))).clicked() {
                        keymap.recording = Some(def.id);
                        keymap.recording_mouse = None;
                    }
                    mouse_cell(ui, &mut keymap, def);
                    if keymap.bindings.contains_key(def.id) || keymap.mouse.contains_key(def.id) {
                        if ui.add(crate::controls::floor_button(ui, tr!("ed-prefs-panel-default", "Default"))).clicked() {
                            keymap.unbind(def.id);
                            keymap.unbind_mouse(def.id);
                        }
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
        let found = conflicts(&keymap);
        if !found.is_empty() {
            ui.separator();
            let warn = crate::theme::ui_tokens(ui.ctx()).warn;
            for c in &found {
                ui.colored_label(warn, tr!("ed-prefs-panel-on-hides", "{ $n } on { $command } hides { $shadows }", n = crate::os_input::host_shortcut(&c.keys), command = c.command, shadows = c.shadows));
            }
        }
    });
    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-prefs-panel-import", "Import…")).clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Keymap", &["ron"])
                .pick_file()
        {
            let mode = import_mode(state.import_replace);
            match regia_core::regular_file::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| import_keymap(&keymap, &text, mode).map_err(|e| e.to_string()))
            {
                Ok(report) => {
                    state.status = format!(
                        "imported {} bindings ({} problems, {} conflicts)",
                        report.applied.len(),
                        report.problems.len(),
                        report.conflicts.len()
                    );
                    keymap = report.keymap;
                }
                Err(err) => state.status = format!("import failed: {err}"),
            }
        }
        if ui.button(tr!("ed-prefs-panel-export", "Export…")).clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Keymap", &["ron"])
                .set_file_name("editor_keymap.ron")
                .save_file()
        {
            let text = keymap_to_text(&keymap, &store.unknown);
            state.status = match crate::level_io::write_atomic(&path, text.as_bytes()) {
                Ok(()) => format!("exported to {}", path.display()),
                Err(err) => format!("export failed: {err}"),
            };
        }
        if ui
            .button(tr!("ed-prefs-panel-reset-all-shortcuts", "Reset all shortcuts"))
            .clicked()
        {
            keymap.clear();
            state.status = "every command is back to its built-in shortcut".to_owned();
        }
        import_replace_toggle(ui, state);
    });
    if keymap != original {
        world.insert_resource(keymap);
    }
    // Extension commands: chords, rebinding and conflicts (ADR-7791).
    crate::extension::actions::keymap_section(ui, world);
}

/// The button that records a command's mouse shortcut. A held command takes none.
fn mouse_cell(ui: &mut egui::Ui, keymap: &mut CommandKeymap, def: &crate::command_palette::CommandDef) {
    if crate::command_palette::HOLD_COMMANDS.contains(&def.id) {
        ui.label("");
        return;
    }
    let text = if keymap.recording_mouse == Some(def.id) {
        tr!(
            "ed-prefs-panel-press-a-mouse-button",
            "press a mouse button (Esc clears)"
        )
    } else {
        tr!("ed-prefs-panel-set-mouse", "Set mouse…")
    };
    let button = ui.add(crate::controls::floor_button(ui, text)).on_hover_text(tr!(
        "ed-prefs-panel-set-mouse-tip",
        "Runs the command with the middle, back or forward mouse button, with Ctrl, Alt or Shift if you hold them"
    ));
    if button.clicked() {
        keymap.recording_mouse = Some(def.id);
        keymap.recording = None;
    }
}

/// The preset picker and Save preset.
fn presets_row(ui: &mut egui::Ui, world: &mut World, state: &mut PrefsPanelState) {
    // The preset files are listed once, and again after a save (not every frame).
    if state.presets.is_none() {
        let dir = presets_dir(world.get_resource::<EditorConfigPaths>());
        state.presets = Some(list_presets(dir.as_deref()));
    }
    let presets = state.presets.clone().unwrap_or_default();
    let active = KeymapStore::active_preset_in(world);
    let mut apply = None;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-prefs-panel-preset", "Preset"));
        let combo = egui::ComboBox::from_id_salt("keymap_preset")
            .selected_text(active.clone().unwrap_or_else(|| "(custom)".to_owned()))
            .show_ui(ui, |ui| {
                for p in &presets {
                    if ui
                        .selectable_label(active.as_deref() == Some(p.name.as_str()), p.name.as_str())
                        .clicked()
                    {
                        apply = Some(p.name.clone());
                    }
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-prefs-panel-keymap-preset", "Keymap preset"),
        );
        let name = ui.add(
            crate::controls::floor_singleline(ui, &mut state.preset_name)
                .hint_text(tr!("ed-prefs-panel-preset-name", "Preset name"))
                .desired_width(140.0),
        );
        crate::a11y_audit::name(
            name,
            egui::WidgetType::TextEdit,
            &tr!("ed-prefs-panel-preset-name", "Preset name"),
        );
        if ui
            .button(tr!("ed-prefs-panel-save-preset", "Save preset"))
            .clicked()
        {
            state.status = match save_preset(world, state.preset_name.trim()) {
                Ok(path) => format!("saved {}", path.display()),
                Err(err) => format!("{}: {}", err.code, err.message),
            };
            state.presets = None;
        }
    });
    if let Some(name) = apply {
        state.status = match apply_preset(world, &name) {
            Ok(report) => format!("{name}: {} shortcuts", report.applied.len()),
            Err(err) => format!("{}: {}", err.code, err.message),
        };
    }
}

/// The drawn keyboard: each key a focusable button colored bound, unbound or conflict for the
/// chosen modifiers; activating a key lists its commands.
fn keyboard_map(ui: &mut egui::Ui, keymap: &CommandKeymap, state: &mut PrefsPanelState) {
    let _span = tracing::trace_span!(target: "regia_editor", "keyboard_map").entered();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal(|ui| {
        for (i, name) in ["Ctrl", "Shift", "Alt"].into_iter().enumerate() {
            if ui.selectable_label(state.map_modifiers[i], name).clicked() {
                state.map_modifiers[i] = !state.map_modifiers[i];
            }
        }
        ui.weak(tr!(
            "ed-prefs-panel-bound-unbound-conflict",
            "Bound, unbound, conflict"
        ));
    });
    let [command, shift, alt] = state.map_modifiers;
    let states = key_states(keymap, command, shift, alt);
    let width = ui.spacing().interact_size.y * 1.6;
    let mut index = 0;
    for row in KEYBOARD_ROWS {
        ui.horizontal(|ui| {
            for &key in *row {
                let st = states.get(index).map_or(KeyState::Unbound, |(_, s)| *s);
                index += 1;
                let (fill, text) = match st {
                    KeyState::Unbound => (tokens.well, tokens.muted),
                    KeyState::Bound => (tokens.signal, tokens.on_signal),
                    KeyState::Conflict => (tokens.warn, tokens.on_signal),
                };
                let button = egui::Button::new(egui::RichText::new(key.symbol_or_name()).color(text))
                    .fill(fill)
                    .min_size(egui::vec2(width, 0.0));
                // Arrow keys draw a glyph: the key name is the accessible name.
                let response = crate::a11y_audit::name(ui.add(button), egui::WidgetType::Button, key.name());
                if response.clicked() {
                    state.chord_filter = Some(KeyChord {
                        command,
                        shift,
                        alt,
                        key,
                    });
                }
            }
        });
    }
}

fn project_tab(ui: &mut egui::Ui, world: &mut World, state: &mut PrefsPanelState) {
    other_matches(ui, state);
    let root = project_root(world);
    if root.is_none() {
        ui.weak(tr!(
            "ed-prefs-panel-open-a-project-to-search",
            "Open a project to search its Regia.toml."
        ));
        return;
    }
    if let Some(err) = &state.project_error {
        ui.colored_label(crate::theme::ui_tokens(ui.ctx()).warn, err);
    }
    ui.horizontal(|ui| {
        if ui
            .button(tr!(
                "ed-prefs-panel-open-project-settings",
                "Open Project Settings"
            ))
            .clicked()
        {
            crate::editor_layout::LayoutRequests::push(
                world,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::ProjectSettings),
            );
        }
        if ui.button(tr!("ed-prefs-panel-reload", "Reload")).clicked() {
            state.project_loaded_for = None;
        }
    });
    let hits = search_rows(&state.project_rows, &state.query);
    if hits.is_empty() {
        ui.weak(tr!(
            "ed-prefs-panel-no-project-setting-matches",
            "No project setting matches"
        ));
    }
    let changed_categories: std::collections::BTreeSet<&str> = state
        .project_rows
        .iter()
        .filter(|row| row.changed == Some(true))
        .filter(|row| !crate::project_settings_ext::IDENTITY_KEYS.contains(&row.key.as_str()))
        .filter_map(|row| row.key.rsplit_once('.').map(|(parent, _)| parent))
        .collect();
    // (keys, category, confirm_identity)
    let mut reset: Option<(Vec<String>, Option<String>, bool)> = None;
    if let Some(key) = state.identity_confirm.clone() {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).warn,
                tr!(
                    "ed-prefs-panel-identity-confirm",
                    "Reset { $key }? It names the project to stores, saves and connected players.",
                    key = key.as_str()
                ),
            );
            if crate::agent_parity::action_button(ui, &crate::agent_parity::PREFS_IDENTITY_RESET_CONFIRM)
                .clicked()
            {
                reset = Some((vec![key.clone()], None, true));
                state.identity_confirm = None;
            }
            if crate::agent_parity::action_button(ui, &crate::agent_parity::PREFS_IDENTITY_RESET_CANCEL)
                .clicked()
            {
                state.identity_confirm = None;
            }
        });
    }
    egui::ScrollArea::vertical().show(ui, |ui| {
        let mut category = String::new();
        egui::Grid::new("prefs_project")
            .num_columns(3)
            .striped(true)
            .show(ui, |ui| {
                for row in hits {
                    let parent = row.key.rsplit_once('.').map_or("", |(parent, _)| parent);
                    if category != parent {
                        category = parent.to_owned();
                        ui.strong(&category);
                        ui.label("");
                        let any_changed = changed_categories.contains(parent);
                        if any_changed
                            && ui
                                .add(crate::controls::floor_button(
                                    ui,
                                    tr!("ed-prefs-panel-reset-2", "Reset { $parent }", parent = parent),
                                ))
                                .clicked()
                        {
                            reset = Some((Vec::new(), Some(parent.to_owned()), false));
                        }
                        ui.end_row();
                    }
                    let label = if row.changed == Some(true) {
                        egui::RichText::new(format!("● {}", row.key)).strong()
                    } else {
                        egui::RichText::new(&row.key)
                    };
                    ui.label(label).on_hover_text(match &row.default {
                        Some(default) => format!("Default: {default}"),
                        None => "No documented default; this key is preserved by Reset.".into(),
                    });
                    ui.monospace(&row.value);
                    if row.changed == Some(true)
                        && ui
                            .add(crate::controls::floor_button(
                                ui,
                                tr!("ed-prefs-panel-revert", "Revert"),
                            ))
                            .clicked()
                    {
                        if crate::project_settings_ext::IDENTITY_KEYS.contains(&row.key.as_str()) {
                            state.identity_confirm = Some(row.key.clone());
                        } else {
                            reset = Some((vec![row.key.clone()], None, false));
                        }
                    }
                    ui.end_row();
                }
            });
    });
    if let Some((keys, category, confirm_identity)) = reset {
        let id = egui::Id::new("project_settings_reset_frame");
        let frame = ui.ctx().cumulative_frame_nr();
        let already_applied = ui.data_mut(|data| data.get_temp::<u64>(id)) == Some(frame);
        if !already_applied {
            ui.data_mut(|data| data.insert_temp(id, frame));
            match crate::project_settings_ext::revert_project_settings(
                world,
                &keys,
                category.as_deref(),
                confirm_identity,
            ) {
                Ok(_) => {
                    state.status = "Project settings reverted (Undo restores the previous values).".into();
                    state.project_loaded_for = None;
                    state.refresh_project(root);
                }
                Err(error) => state.status = error.message,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn raw(events: Vec<egui::Event>, frame: u32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1000.0),
            )),
            time: Some(f64::from(frame) / 60.0),
            predicted_dt: 1.0 / 60.0,
            events,
            ..Default::default()
        }
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// One editor frame: the palette's key handler (which captures chords) then the panel.
    fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>, n: &mut u32) {
        frame_events(ctx, world, events, n);
    }

    /// [`frame`], answering the frame's accessibility output events (focus changes).
    fn frame_events(
        ctx: &egui::Context,
        world: &mut World,
        events: Vec<egui::Event>,
        n: &mut u32,
    ) -> Vec<egui::output::OutputEvent> {
        *n += 1;
        let mut out = ctx.run_ui(raw(events, *n), |ui| {
            crate::command_palette::show(ui.ctx(), world, false);
            egui::CentralPanel::default().show(ui, |ui| preferences_panel(ui, world));
        });
        out.textures_delta.clear();
        out.platform_output.events
    }

    /// From a fresh Keymap tab, presses Tab `tabs` times then Enter; answers the world.
    fn tab_then_enter(tabs: usize, setup: &dyn Fn(&mut World)) -> World {
        let ctx = egui::Context::default();
        let mut world = World::new();
        setup(&mut world);
        let mut n = 0;
        frame(&ctx, &mut world, vec![], &mut n);
        for _ in 0..tabs {
            frame(&ctx, &mut world, vec![key(egui::Key::Tab)], &mut n);
        }
        frame(&ctx, &mut world, vec![key(egui::Key::Enter)], &mut n);
        frame(&ctx, &mut world, vec![], &mut n);
        world
    }

    fn keymap_tab_state(world: &mut World) {
        world.insert_resource(PrefsPanelState {
            keymap_tab: true,
            ..Default::default()
        });
    }

    #[test]
    fn press_a_key_is_reachable_by_keyboard_and_lists_the_chord() {
        // Tab through the panel until Enter on the focused widget starts the capture.
        let reached = (1..=12).find(|&tabs| {
            let world = tab_then_enter(tabs, &keymap_tab_state);
            world.get_resource::<ChordCapture>().is_some_and(|c| c.active)
        });
        let tabs = reached.expect("Press a key… is reachable with Tab and Enter");
        // Then the next key press is captured (no shortcut runs) and becomes the filter.
        let ctx = egui::Context::default();
        let mut world = World::new();
        keymap_tab_state(&mut world);
        let mut n = 0;
        frame(&ctx, &mut world, vec![], &mut n);
        for _ in 0..tabs {
            frame(&ctx, &mut world, vec![key(egui::Key::Tab)], &mut n);
        }
        frame(&ctx, &mut world, vec![key(egui::Key::Enter)], &mut n);
        frame(&ctx, &mut world, vec![key(egui::Key::W)], &mut n);
        frame(&ctx, &mut world, vec![], &mut n);
        let state = world.resource::<PrefsPanelState>();
        assert_eq!(state.chord_filter, KeyChord::parse("W"));
        assert!(!world.resource::<ChordCapture>().active);
        let found = lookup(world.resource::<CommandKeymap>(), KeyChord::parse("W").unwrap());
        assert!(found.uses.iter().any(|u| u.id == "gizmo.translate"), "{found:?}");
    }

    /// The focused node of one preferences frame, with AccessKit on.
    fn focused_node(ctx: &egui::Context, world: &mut World, n: &mut u32) -> egui::accesskit::Node {
        ctx.enable_accesskit();
        *n += 1;
        let mut out = ctx.run_ui(raw(Vec::new(), *n), |ui| {
            crate::command_palette::show(ui.ctx(), world, false);
            egui::CentralPanel::default().show(ui, |ui| preferences_panel(ui, world));
        });
        out.textures_delta.clear();
        let update = out
            .platform_output
            .accesskit_update
            .unwrap_or_else(|| egui::accesskit::TreeUpdate {
                nodes: Vec::new(),
                tree: None,
                focus: egui::accesskit::NodeId(0),
                tree_id: egui::accesskit::TreeId::ROOT,
            });
        update
            .nodes
            .into_iter()
            .find(|(id, _)| *id == update.focus)
            .map(|(_, node)| node)
            .expect("the capture field has keyboard focus")
    }

    /// While the shortcut field is listening, a reader hears that it is listening and that Escape
    /// leaves without changing a binding.
    #[test]
    fn a11_shortcut_capture_announces_listening_and_how_to_leave() {
        let tabs = (1..=12)
            .find(|&tabs| {
                let world = tab_then_enter(tabs, &keymap_tab_state);
                world
                    .get_resource::<ChordCapture>()
                    .is_some_and(|capture| capture.active)
            })
            .expect("Press a key… is reachable with Tab and Enter");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut world = World::new();
        keymap_tab_state(&mut world);
        let mut n = 0;
        frame(&ctx, &mut world, vec![], &mut n);
        for _ in 0..tabs {
            frame(&ctx, &mut world, vec![key(egui::Key::Tab)], &mut n);
        }
        frame(&ctx, &mut world, vec![key(egui::Key::Enter)], &mut n);
        assert!(world.resource::<ChordCapture>().active);
        let node = focused_node(&ctx, &mut world, &mut n);
        let description = node.description().unwrap_or("").to_lowercase();
        assert!(
            description.contains("listening") && description.contains("escape"),
            "accessible description {description:?}, label {:?}",
            node.label()
        );
        let says = crate::a11y_reader::announce(&node, |_| None).to_lowercase();
        assert!(
            says.contains("listening") && says.contains("escape"),
            "a reader says {says:?}"
        );
    }

    #[test]
    fn the_keyboard_map_opens_from_the_keyboard() {
        let reached = (1..=12).any(|tabs| {
            let world = tab_then_enter(tabs, &keymap_tab_state);
            world.resource::<PrefsPanelState>().show_keyboard
        });
        assert!(reached, "Keyboard map is reachable with Tab and Enter");
    }

    /// The picker lists `system` then each loaded language by its own name; the test locales only
    /// when their preference is on (spec 126 § 7.4, § 8).
    #[test]
    fn language_picker_lists_loaded_languages_by_name() {
        crate::l10n::with(|state| *state = crate::l10n::EditorL10n::default());
        let plain = language_choices(false);
        let tags: Vec<&str> = plain.iter().map(|(tag, _)| tag.as_str()).collect();
        assert_eq!(tags, ["system", "de", "en"]);
        assert_eq!(plain[1].1, "Deutsch (de)");
        assert_eq!(plain[2].1, "English (en)");
        assert!(plain[0].1.starts_with("System ("), "{:?}", plain[0]);
        let tests = language_choices(true);
        for tag in crate::l10n::runtime::TEST_LOCALES {
            assert!(tests.iter().any(|(t, _)| t == tag), "{tag} missing: {tests:?}");
        }
    }

    /// The language row is a combo box a keyboard user opens and picks from; the choice is written
    /// to the preference (a setting, so it never reaches the undo stack).
    #[test]
    fn language_picker_is_keyboard_operable() {
        crate::l10n::with(|state| *state = crate::l10n::EditorL10n::default());
        let setup = |world: &mut World| {
            world.insert_resource(EditorPreferences::default());
            world.insert_resource(PrefsPanelState {
                query: "language".into(),
                ..Default::default()
            });
        };
        // Tab stops at the language combo box (named for screen readers), so Enter never lands
        // on another row's control, such as a browse button that opens a native dialog.
        let combo_focused = |events: &[egui::output::OutputEvent]| {
            events.iter().any(|e| {
                matches!(e, egui::output::OutputEvent::FocusGained(info)
                    if info.typ == egui::WidgetType::ComboBox)
            })
        };
        let mut picked = None;
        let mut reached = false;
        for downs in 1..=3 {
            let ctx = egui::Context::default();
            let mut world = World::new();
            setup(&mut world);
            let mut n = 0;
            frame(&ctx, &mut world, vec![], &mut n);
            let on_combo = (0..16)
                .any(|_| combo_focused(&frame_events(&ctx, &mut world, vec![key(egui::Key::Tab)], &mut n)));
            if !on_combo {
                continue;
            }
            reached = true;
            frame(&ctx, &mut world, vec![key(egui::Key::Enter)], &mut n);
            for _ in 0..downs {
                frame(&ctx, &mut world, vec![key(egui::Key::ArrowDown)], &mut n);
            }
            frame(&ctx, &mut world, vec![key(egui::Key::Enter)], &mut n);
            frame(&ctx, &mut world, vec![], &mut n);
            let value = world
                .resource::<EditorPreferences>()
                .text(crate::l10n::runtime::LANGUAGE_PREF);
            if value != crate::l10n::runtime::SYSTEM_LANGUAGE {
                let undo = world
                    .get_resource::<crate::command::UndoStack>()
                    .map_or(0, crate::command::UndoStack::undo_depth);
                picked = Some((value, undo));
                break;
            }
        }
        assert!(reached, "Tab reaches the language combo box");
        let (picked, undo) = picked.expect("the language picker opens and picks with Tab, arrows and Enter");
        assert!(["de", "en"].contains(&picked.as_str()), "{picked}");
        assert_eq!(undo, 0, "a language choice is a setting, not an edit");
    }

    #[test]
    fn reset_category_is_reachable_by_keyboard() {
        let setup = |world: &mut World| {
            let mut prefs = EditorPreferences::default();
            prefs.set("camera.fly_speed", &PrefValue::Float(20.0)).unwrap();
            world.insert_resource(prefs);
            world.insert_resource(PrefsPanelState {
                query: "fly speed".into(),
                ..Default::default()
            });
        };
        let reached = (1..=12).any(|tabs| {
            let world = tab_then_enter(tabs, &setup);
            world
                .resource::<EditorPreferences>()
                .is_default("camera.fly_speed")
        });
        assert!(
            reached,
            "Reset category (or Reset) is reachable with Tab and Enter"
        );
    }

    #[test]
    fn project_revert_and_category_reset_are_keyboard_operable() {
        let root = regia_test_utils::unique_temp_dir("project-reset-keyboard");
        std::fs::create_dir_all(&root).unwrap();
        let original = "[project]\nname='Demo'\nid='com.example.demo'\nversion='2.0.0'\nbuild_number=42\n";
        let mut reached_key = false;
        let mut reached_category = false;
        for tabs in 1..=18 {
            let setup = |world: &mut World| {
                crate::level_io::write_atomic(&root.join("Regia.toml"), original.as_bytes()).unwrap();
                world.insert_resource(crate::agent_ext::EditorProject {
                    root: Some(root.clone()),
                });
                world.insert_resource(crate::command::UndoStack::default());
                world.insert_resource(PrefsPanelState {
                    project_tab: true,
                    query: "project.version".into(),
                    ..Default::default()
                });
            };
            let world = tab_then_enter(tabs, &setup);
            let table: toml::Table =
                toml::from_str(&std::fs::read_to_string(root.join("Regia.toml")).unwrap()).unwrap();
            if table["project"]["version"].as_str() == Some("0.1.0") {
                assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
                if table["project"]["build_number"].as_integer() == Some(1) {
                    reached_category = true;
                } else {
                    reached_key = true;
                }
            }
        }
        assert!(reached_key, "Revert is reached with Tab and Enter");
        assert!(
            reached_category,
            "Reset project includes the filtered-out build_number"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_shared_search_finds_project_settings_keys() {
        let root = regia_test_utils::unique_temp_dir("prefs-project-search");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname = 'Demo'\n[platforms.android]\nrender_profile = 'mobile'\n",
        )
        .unwrap();
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(PrefsPanelState {
            query: "render_profile".into(),
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let mut n = 0;
        frame(&ctx, &mut world, vec![], &mut n);
        let state = world.resource::<PrefsPanelState>();
        let hits = search_rows(&state.project_rows, &state.query);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "platforms.android.render_profile");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_keymap_widget_is_named_and_a_map_key_is_reachable_by_tab() {
        use crate::canvas_keys::test_input::{frame as ak_frame, key as ak_key, tab_to};
        let mut world = World::new();
        world.insert_resource(PrefsPanelState {
            keymap_tab: true,
            show_keyboard: true,
            query: "zzzz".into(), // no grid rows: the map's keys come early in the Tab order
            ..Default::default()
        });
        let ctx = egui::Context::default();
        let size = [1400.0, 1000.0];
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| preferences_panel(ui, &mut world));
        };
        ak_frame(&ctx, size, vec![], &mut draw);
        let update = ak_frame(&ctx, size, vec![], &mut draw);
        assert_eq!(crate::a11y_audit::unnamed_widgets(&update), Vec::<String>::new());
        tab_to(&ctx, size, "Down", false, 120, &mut draw);
        ak_frame(
            &ctx,
            size,
            vec![ak_key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        assert_eq!(
            world.resource::<PrefsPanelState>().chord_filter,
            KeyChord::parse("ArrowDown")
        );
        // The Preferences tab (every row, one changed) and the Project Settings tab name every widget too.
        let mut prefs = EditorPreferences::default();
        prefs.set("camera.fly_speed", &PrefValue::Float(20.0)).unwrap();
        world.insert_resource(prefs);
        for project_tab in [false, true] {
            world.insert_resource(PrefsPanelState {
                project_tab,
                ..Default::default()
            });
            let ctx = egui::Context::default();
            let mut draw = |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| preferences_panel(ui, &mut world));
            };
            ak_frame(&ctx, size, vec![], &mut draw);
            let update = ak_frame(&ctx, size, vec![], &mut draw);
            assert_eq!(
                crate::a11y_audit::unnamed_widgets(&update),
                Vec::<String>::new(),
                "project tab {project_tab}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Theme (spec addendum § 21, ADR-7838)

/// The Theme page's own state: the name typed for Save as.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemePageState {
    /// The name the next Save as uses.
    pub save_name: String,
}

/// Accessible name of the accent color button on the Theme page (and its hex field with ` hex`).
pub const ACCENT_NAME: &str = "Accent color";

/// Makes `picked` the accent of `tokens`: the ink on it is refitted to 4.5:1, and the link, active and
/// selected colors that repeated the old accent repeat the new one. A role the theme colors on its own
/// stays.
fn set_signal(tokens: &mut crate::theme::ThemeTokens, picked: egui::Color32) {
    let old = std::mem::replace(&mut tokens.signal, picked);
    for role in [
        &mut tokens.widgets.link,
        &mut tokens.accents.active,
        &mut tokens.accents.select,
    ] {
        if *role == old {
            *role = picked;
        }
    }
    tokens.on_signal = crate::ui_roles::fit_contrast(tokens.on_signal, &[picked], crate::a11y_audit::TEXT_AA);
}

/// A color row: the label, a color button and a hex field, both named for screen readers. The hex
/// field keeps what is typed until it parses (`#rrggbb` or `#rrggbbaa`), so it is the keyboard path
/// to every color. Returns the new color when either changed it.
fn color_row(ui: &mut egui::Ui, id: &str, name: &str, color: egui::Color32) -> Option<egui::Color32> {
    let mut next = None;
    ui.horizontal(|ui| {
        ui.label(name);
        let mut picked = color;
        let button = egui::color_picker::color_edit_button_srgba(
            ui,
            &mut picked,
            egui::color_picker::Alpha::OnlyBlend,
        );
        let button = crate::a11y_audit::name(button, egui::WidgetType::ColorButton, name);
        if button.changed() && picked != color {
            next = Some(picked);
        }
        let hex_id = ui.make_persistent_id(("theme_hex", id));
        let current = hex_text(next.unwrap_or(color));
        let mut text: String = ui
            .data_mut(|d| d.get_temp(hex_id))
            .unwrap_or_else(|| current.clone());
        let field = ui.add(crate::controls::floor_singleline(ui, &mut text).desired_width(90.0));
        let field = crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-prefs-panel-hex", "{ $name } hex", name = name),
        );
        if field.changed()
            && let Ok(parsed) = crate::theme::parse_color(&serde_json::Value::String(text.trim().to_string()))
            && parsed != color
        {
            next = Some(parsed);
        }
        if field.has_focus() {
            ui.data_mut(|d| d.insert_temp(hex_id, text));
        } else {
            ui.data_mut(|d| d.remove::<String>(hex_id));
        }
    });
    next
}

fn hex_text(color: egui::Color32) -> String {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    }
}

/// The selection and transform gizmo look rows of the Theme page: four colors and the gizmo's
/// size and opacity, each a preference laid over the theme with a "use the theme's" button.
fn selection_and_gizmo_rows(
    ui: &mut egui::Ui,
    tokens: &crate::theme::ThemeTokens,
    prefs: &mut EditorPreferences,
    state: &mut PrefsPanelState,
) {
    use crate::editor_prefs::{GIZMO_OPACITY_PREF, GIZMO_SIZE_PREF, OVERLAY_COLOR_PREFS};
    let shown = {
        let mut base = tokens.clone();
        crate::editor_prefs::overlay_overrides(prefs).apply_to(&mut base);
        base.overlay
    };
    let use_theme = |ui: &mut egui::Ui, prefs: &mut EditorPreferences, key: &str, label: &str| {
        if !prefs.is_default(key)
            && crate::a11y_audit::glyph_button(
                ui,
                "Use theme",
                &tr!(
                    "ed-prefs-panel-use-the-theme-s",
                    "{ $label }: use the theme's",
                    label = label
                ),
            )
            .clicked()
        {
            let _ = prefs.reset(key);
        }
    };
    let colors = [
        (
            OVERLAY_COLOR_PREFS[0],
            tr!("ed-prefs-panel-selection-color", "Selection color"),
            shown.selection_outline,
        ),
        (
            OVERLAY_COLOR_PREFS[1],
            tr!("ed-prefs-panel-hover-color", "Hover color"),
            shown.selection_hover,
        ),
        (
            OVERLAY_COLOR_PREFS[2],
            tr!("ed-prefs-panel-locked-selection-color", "Locked selection color"),
            shown.selection_locked,
        ),
        (
            OVERLAY_COLOR_PREFS[3],
            tr!("ed-prefs-panel-gizmo-hover-color", "Gizmo hover color"),
            shown.gizmo_hover,
        ),
    ];
    for (key, label, color) in colors {
        if let Some(color) = color_row(ui, key, &label, color) {
            let [r, g, b, _] = color.to_srgba_unmultiplied();
            if let Err(err) = prefs.set(key, &PrefValue::Text(format!("#{r:02x}{g:02x}{b:02x}"))) {
                state.status = err.to_string();
            }
        }
        use_theme(ui, prefs, key, &label);
    }
    let numbers = [
        (
            GIZMO_SIZE_PREF,
            tr!("ed-prefs-panel-gizmo-size", "Gizmo size"),
            shown.gizmo_size,
            crate::theme::GIZMO_SIZE_RANGE,
            1.0,
        ),
        (
            GIZMO_OPACITY_PREF,
            tr!("ed-prefs-panel-gizmo-opacity", "Gizmo opacity"),
            shown.gizmo_opacity,
            crate::theme::GIZMO_OPACITY_RANGE,
            0.01,
        ),
    ];
    for (key, label, value, range, speed) in numbers {
        ui.horizontal(|ui| {
            let name = ui.label(label.as_str());
            let mut edited = value;
            let field = ui
                .add(egui::DragValue::new(&mut edited).range(range).speed(speed))
                .labelled_by(name.id);
            let field = crate::a11y_audit::name(field, egui::WidgetType::DragValue, &label);
            if field.changed()
                && edited != value
                && let Err(err) = prefs.set(key, &PrefValue::Float(f64::from(edited)))
            {
                state.status = err.to_string();
            }
            use_theme(ui, prefs, key, &label);
        });
    }
}

/// The Theme tab: the theme choice and saved themes, the accent and every token with a live
/// preview, the diagnostic colors, Save as, import and export. Token edits change the world's
/// theme at once (`editor.set_theme`); Save as keeps them (`editor.theme_save`).
#[tracing::instrument(target = "regia_editor", skip_all, name = "preferences_theme_tab")]
fn theme_tab(ui: &mut egui::Ui, world: &mut World, state: &mut PrefsPanelState) {
    use crate::editor_prefs::{AppearanceStatus, CUSTOM_THEME_PREF, DIAGNOSTIC_COLOR_PREFS, THEME_CHOICES};
    let mut page = world.remove_resource::<ThemePageState>().unwrap_or_default();
    let mut prefs = world
        .get_resource_or_insert_with(EditorPreferences::default)
        .clone();
    let before = prefs.generation();
    let config_dir = world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|p| p.dir.clone());
    let saved = config_dir
        .as_deref()
        .map(crate::theme::list_custom_themes)
        .unwrap_or_default();
    let mut tokens = crate::theme::tokens(world).clone();
    let original = tokens.clone();
    let warn = crate::theme::ui_tokens(ui.ctx()).warn;
    if let Some(err) = world
        .get_resource::<AppearanceStatus>()
        .and_then(|s| s.custom_theme_error.clone())
    {
        ui.colored_label(
            warn,
            tr!(
                "ed-prefs-panel-custom-theme-not-loaded",
                "Custom theme not loaded: { $err }",
                err = err
            ),
        );
    }
    let custom = prefs.text(CUSTOM_THEME_PREF);
    let choice =
        crate::os_accessibility::theme_choice(&prefs, &crate::os_accessibility::current(world)).to_owned();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-prefs-panel-theme", "Theme"));
        let shown = if custom.is_empty() {
            crate::theme::theme_display_name(&choice)
        } else {
            format!("{custom} (saved)")
        };
        let combo = egui::ComboBox::from_id_salt("prefs_theme_choice")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for c in THEME_CHOICES {
                    if ui
                        .selectable_label(
                            custom.is_empty() && choice == *c,
                            crate::theme::theme_display_name(c),
                        )
                        .clicked()
                    {
                        let _ = prefs.set("appearance.theme", &PrefValue::Text((*c).to_owned()));
                        let _ = prefs.reset(CUSTOM_THEME_PREF);
                    }
                }
                for name in &saved {
                    if ui
                        .selectable_label(
                            custom == *name,
                            tr!("ed-prefs-panel-saved", "{ $name } (saved)", name = name),
                        )
                        .clicked()
                    {
                        let _ = prefs.set(CUSTOM_THEME_PREF, &PrefValue::Text(name.clone()));
                    }
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-prefs-panel-theme", "Theme"),
        );
    });
    if let Some(color) = color_row(ui, "signal", ACCENT_NAME, tokens.signal) {
        set_signal(&mut tokens, color);
    }
    let failing = crate::a11y_audit::editor_contrast(&tokens)
        .iter()
        .filter(|row| !row.passes())
        .count();
    if failing == 0 {
        ui.weak(tr!(
            "ed-prefs-panel-contrast-every-text-and-control",
            "Contrast: every text and control pair meets WCAG AA"
        ));
    } else {
        ui.colored_label(
            warn,
            tr!(
                "ed-prefs-panel-contrast-text-or-control-pairs",
                "Contrast: { $failing } text or control pairs are below WCAG AA.",
                failing = failing
            ),
        )
        .on_hover_text(tr!(
            "ed-prefs-panel-agent-editor-a11y-contrast-lists",
            "Agent: editor.a11y_contrast lists them"
        ));
    }
    ui.collapsing(
        tr!("ed-prefs-panel-diagnostic-colors", "Diagnostic colors"),
        |ui| {
            let defaults = {
                let mut base = tokens.clone();
                crate::editor_prefs::diagnostic_colors(&prefs).apply_to(&mut base);
                base
            };
            let rows = [
                (
                    DIAGNOSTIC_COLOR_PREFS[0],
                    "Error color",
                    crate::theme::DiagnosticLevel::Error,
                ),
                (
                    DIAGNOSTIC_COLOR_PREFS[1],
                    "Warning color",
                    crate::theme::DiagnosticLevel::Warning,
                ),
                (
                    DIAGNOSTIC_COLOR_PREFS[2],
                    "Info color",
                    crate::theme::DiagnosticLevel::Info,
                ),
                (
                    DIAGNOSTIC_COLOR_PREFS[3],
                    "Success color",
                    crate::theme::DiagnosticLevel::Success,
                ),
            ];
            for (key, label, level) in rows {
                let shown = crate::theme::diagnostic_color(&defaults, level);
                if let Some(color) = color_row(ui, key, label, shown) {
                    let [r, g, b, _] = color.to_srgba_unmultiplied();
                    if let Err(err) = prefs.set(key, &PrefValue::Text(format!("#{r:02x}{g:02x}{b:02x}"))) {
                        state.status = err.to_string();
                    }
                }
                if !prefs.is_default(key)
                    && crate::a11y_audit::glyph_button(
                        ui,
                        "Use theme",
                        &tr!(
                            "ed-prefs-panel-use-the-theme-s",
                            "{ $label }: use the theme's",
                            label = label
                        ),
                    )
                    .clicked()
                {
                    let _ = prefs.reset(key);
                }
            }
        },
    );
    ui.collapsing(
        tr!("ed-prefs-panel-selection-and-gizmo", "Selection and gizmo"),
        |ui| selection_and_gizmo_rows(ui, &tokens, &mut prefs, state),
    );
    ui.collapsing(tr!("ed-prefs-panel-every-color", "Every color"), |ui| {
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for (key, slot) in tokens.color_slots_mut() {
                if let Some(color) = color_row(ui, &key, &crate::theme::token_label(&key), *slot) {
                    *slot = color;
                }
            }
        });
    });
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-prefs-panel-name", "Name"));
        let field = ui.add(crate::controls::floor_singleline(ui, &mut page.save_name).desired_width(160.0));
        crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-prefs-panel-theme-name", "Theme name"),
        );
        if ui
            .button(tr!("ed-prefs-panel-save-theme-as", "Save theme as…"))
            .clicked()
        {
            state.status = match &config_dir {
                None => "Not saved: no user config directory this session".to_owned(),
                Some(dir) => match crate::theme::save_custom_theme(dir, &page.save_name, &tokens) {
                    Ok(path) => {
                        let _ = prefs.set(CUSTOM_THEME_PREF, &PrefValue::Text(page.save_name.clone()));
                        format!("Saved {}", path.display())
                    }
                    Err(err) => format!("Not saved: {err}"),
                },
            };
        }
    });
    ui.horizontal(|ui| {
        if ui
            .button(tr!("ed-prefs-panel-import-theme", "Import theme…"))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Editor theme", &["ron"])
                .pick_file()
        {
            state.status = match (crate::theme::read_theme_file(&path), &config_dir) {
                (Err(err), _) => format!("Import failed: {err}"),
                (Ok(_), None) => "Import failed: no user config directory this session".to_owned(),
                (Ok((name, imported)), Some(dir)) => {
                    let name = if crate::theme::valid_theme_name(&name) {
                        name
                    } else {
                        "imported".to_owned()
                    };
                    match crate::theme::save_custom_theme(dir, &name, &imported) {
                        Ok(_) => {
                            let _ = prefs.set(CUSTOM_THEME_PREF, &PrefValue::Text(name.clone()));
                            format!("Imported {name}")
                        }
                        Err(err) => format!("Import failed: {err}"),
                    }
                }
            };
        }
        if ui
            .button(tr!("ed-prefs-panel-export-theme", "Export theme…"))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .add_filter("Editor theme", &["ron"])
                .set_file_name(format!("my{}", crate::theme::THEME_FILE_SUFFIX))
                .save_file()
        {
            let name = if page.save_name.is_empty() {
                "exported"
            } else {
                page.save_name.as_str()
            };
            let text = crate::theme::theme_file_to_text(name, &tokens);
            state.status = match crate::level_io::write_atomic(&path, text.as_bytes()) {
                Ok(()) => format!("Exported to {}", path.display()),
                Err(err) => format!("Export failed: {err}"),
            };
        }
        if ui
            .button(tr!("ed-prefs-panel-revert-edits", "Revert edits"))
            .clicked()
        {
            crate::editor_prefs::apply_appearance(world);
            tokens = crate::theme::tokens(world).clone();
            state.status = "Theme edits reverted".to_owned();
        }
    });
    if tokens != original {
        world.insert_resource(tokens);
    }
    if prefs.generation() != before {
        world.insert_resource(prefs);
    }
    world.insert_resource(page);
}

#[cfg(test)]
mod theme_tab_tests {
    use super::*;

    fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| preferences_panel(ui, world));
        });
        output.textures_delta.clear();
        output
    }

    fn theme_world() -> World {
        let mut world = World::new();
        world.insert_resource(PrefsPanelState {
            theme_tab: true,
            ..Default::default()
        });
        world
    }

    fn focused_name(output: &egui::FullOutput) -> Option<String> {
        let update = output.platform_output.accesskit_update.as_ref()?;
        update
            .nodes
            .iter()
            .find(|(id, _)| *id == update.focus)
            .and_then(|(_, node)| node.label().map(str::to_string))
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// The keyboard path: Tab reaches the accent's hex field, typing a color there changes the live
    /// theme (no pointer event at all).
    #[test]
    fn the_accent_is_reachable_and_editable_from_the_keyboard() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut world = theme_world();
        frame(&ctx, &mut world, Vec::new());
        let target = format!("{ACCENT_NAME} hex");
        let mut reached = false;
        let mut seen = Vec::new();
        for _ in 0..40 {
            let output = frame(&ctx, &mut world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
            let name = focused_name(&output).unwrap_or_default();
            if name == target {
                reached = true;
                break;
            }
            seen.push(name);
        }
        assert!(reached, "Tab never reached {target}: {seen:?}");
        let mut events = vec![key(egui::Key::End, egui::Modifiers::NONE)];
        events.extend((0..12).map(|_| key(egui::Key::Backspace, egui::Modifiers::NONE)));
        events.push(egui::Event::Text("#00ff00".to_string()));
        frame(&ctx, &mut world, events);
        assert_eq!(
            crate::theme::tokens(&world).signal,
            egui::Color32::from_rgb(0, 255, 0),
            "typing the hex changed the accent"
        );
    }

    /// A picked accent keeps its label readable and takes along the roles that repeated the old one,
    /// but not a role the theme colors on its own.
    #[test]
    fn a_picked_accent_keeps_its_ink_readable_and_its_followers_in_step() {
        for picked in [
            egui::Color32::from_rgb(0, 255, 0),
            egui::Color32::from_rgb(20, 20, 90),
            egui::Color32::from_rgb(128, 128, 128),
        ] {
            let mut tokens = crate::theme::ThemeTokens::regia_default();
            let own = egui::Color32::from_rgb(9, 8, 7);
            tokens.accents.active = own;
            set_signal(&mut tokens, picked);
            assert_eq!(tokens.signal, picked);
            assert_eq!(tokens.widgets.link, picked);
            assert_eq!(tokens.accents.select, picked);
            assert_eq!(tokens.accents.active, own);
            let ratio = crate::a11y_audit::contrast_ratio(tokens.on_signal, picked);
            assert!(ratio >= crate::a11y_audit::TEXT_AA, "{picked:?}: {ratio}");
        }
    }

    /// The named-widget rule (a11y_audit): every interactive node of the Theme tab has a name.
    #[test]
    fn every_theme_tab_widget_is_named() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut world = theme_world();
        frame(&ctx, &mut world, Vec::new());
        let output = frame(&ctx, &mut world, Vec::new());
        let update = output.platform_output.accesskit_update.expect("accesskit is on");
        let names = crate::a11y_audit::widget_names(&update);
        assert!(
            crate::a11y_audit::unnamed_widgets(&update).is_empty(),
            "{names:?}"
        );
        for want in ["Theme", "Theme name", "Save theme as…", "Search preferences"] {
            assert!(names.iter().any(|(_, n)| n == want), "{want} missing: {names:?}");
        }
        // A color button is an AccessKit color well (outside the audit's operable roles): its name
        // is checked on the node itself.
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some(ACCENT_NAME)),
            "the accent's color button is named"
        );
    }
}
