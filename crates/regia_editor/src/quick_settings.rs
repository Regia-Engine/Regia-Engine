// SPDX-License-Identifier: MPL-2.0
//! Quick settings on the project browser (ADR-13622): the editor language, theme, UI scale and
//! default layout, chosen before any project opens. Each choice writes the user preference it
//! stands for (`appearance.language`, `appearance.theme`, `appearance.ui_scale`, `layout.restore`),
//! saves the preferences file and applies in the same frame, the same path the Preferences window
//! and `editor.prefs_set` take. Preferences are settings, not document edits, so nothing reaches
//! the undo stack. On a first run (no preferences file yet) the section starts open.

use regia_ecs::prelude::World;

use crate::editor_prefs::{
    CUSTOM_THEME_PREF, EditorConfigPaths, EditorPreferences, PrefValue, THEME_CHOICES,
};

/// The UI scale choices the section offers (the preference itself accepts 0.5 to 3.0).
pub const UI_SCALES: [f64; 4] = [1.0, 1.25, 1.5, 2.0];

/// The preference behind the Theme choice.
const THEME_PREF: &str = "appearance.theme";

/// The preference behind the Default layout choice: true opens a project with its saved layout,
/// false with the built-in one.
pub const LAYOUT_PREF: &str = "layout.restore";

/// One preference write: a new value, or `None` to put the key back to its default.
type Edit = (&'static str, Option<PrefValue>);

/// Whether this run started with no preferences file, read once per egui context so a frame never
/// touches the file system for it.
fn first_run(ctx: &egui::Context, world: &World) -> bool {
    let id = egui::Id::new("project-browser-quick-settings-first-run");
    if let Some(known) = ctx.data(|d| d.get_temp::<bool>(id)) {
        return known;
    }
    let first = world
        .get_resource::<EditorConfigPaths>()
        .and_then(EditorConfigPaths::prefs_file)
        .is_some_and(|path| !path.exists());
    ctx.data_mut(|d| d.insert_temp(id, first));
    first
}

/// The percent label of a UI scale, such as `125`.
fn percent(scale: f64) -> String {
    format!("{}", (scale * 100.0).round() as i64)
}

/// Draws the Quick settings section of the project browser and applies a choice at once.
pub fn quick_settings_section(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!("quick_settings_section").entered();
    crate::editor_prefs::load_prefs(world);
    let open_first = first_run(ui.ctx(), world);
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let language = prefs.text(crate::l10n::runtime::LANGUAGE_PREF);
    let test_locales = prefs.get(crate::l10n::runtime::TEST_LOCALES_PREF) == Some(PrefValue::Bool(true));
    let theme = prefs.text(THEME_PREF);
    let custom = prefs.text(CUSTOM_THEME_PREF);
    let scale = prefs.float("appearance.ui_scale");
    let restore = prefs.bool(LAYOUT_PREF);
    let mut edits: Vec<Edit> = Vec::new();
    egui::CollapsingHeader::new(tr!("ed-quick-settings-quick-settings", "Quick settings"))
        .id_salt("project-browser-quick-settings")
        .default_open(open_first)
        .show(ui, |ui| {
            egui::Grid::new("project-browser-quick-settings-grid")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label(tr!("ed-quick-settings-language", "Language"));
                    if let Some(next) = crate::prefs_panel::language_picker(
                        ui,
                        "project-browser-quick-language",
                        &language,
                        test_locales,
                        &tr!("ed-quick-settings-editor-language", "Editor language"),
                    ) {
                        edits.push((crate::l10n::runtime::LANGUAGE_PREF, Some(PrefValue::Text(next))));
                    }
                    ui.end_row();

                    ui.label(tr!("ed-quick-settings-theme", "Theme"));
                    ui.horizontal_wrapped(|ui| {
                        for choice in THEME_CHOICES {
                            let on = custom.is_empty() && theme == *choice;
                            let label = crate::theme::theme_display_name(choice);
                            let chip = ui.selectable_label(on, &label);
                            let chip = crate::a11y_audit::name(
                                chip,
                                egui::WidgetType::SelectableLabel,
                                &tr!("ed-quick-settings-theme-choice", "Theme { $name }", name = label),
                            );
                            if chip.clicked() && !on {
                                edits.push((THEME_PREF, Some(PrefValue::Text((*choice).to_owned()))));
                                edits.push((CUSTOM_THEME_PREF, None));
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(tr!("ed-quick-settings-ui-scale", "UI scale"));
                    ui.horizontal_wrapped(|ui| {
                        for choice in UI_SCALES {
                            let on = (scale - choice).abs() < 1e-6;
                            let shown = percent(choice);
                            let chip = ui.selectable_label(
                                on,
                                tr!(
                                    "ed-quick-settings-scale-percent",
                                    "{ $percent }%",
                                    percent = shown
                                ),
                            );
                            let chip = crate::a11y_audit::name(
                                chip,
                                egui::WidgetType::SelectableLabel,
                                &tr!(
                                    "ed-quick-settings-scale-choice",
                                    "UI scale { $percent }%",
                                    percent = shown
                                ),
                            );
                            if chip.clicked() && !on {
                                edits.push(("appearance.ui_scale", Some(PrefValue::Float(choice))));
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(tr!("ed-quick-settings-default-layout", "Default layout"));
                    ui.horizontal_wrapped(|ui| {
                        let choices = [
                            (true, tr!("ed-quick-settings-saved-layout", "Saved layout")),
                            (false, tr!("ed-quick-settings-built-in-layout", "Built-in layout")),
                        ];
                        for (value, label) in choices {
                            let on = restore == value;
                            let chip = ui.selectable_label(on, &label);
                            let chip = crate::a11y_audit::name(
                                chip,
                                egui::WidgetType::SelectableLabel,
                                &tr!(
                                    "ed-quick-settings-layout-choice",
                                    "Default layout { $choice }",
                                    choice = label
                                ),
                            );
                            if chip.clicked() && !on {
                                edits.push((LAYOUT_PREF, Some(PrefValue::Bool(value))));
                            }
                        }
                    });
                    ui.end_row();
                });
        });
    if !edits.is_empty() {
        write_and_apply(ui.ctx(), world, &edits);
    }
}

/// Writes `edits` to the preferences, saves the file and applies the change to `ctx` and `world`.
fn write_and_apply(ctx: &egui::Context, world: &mut World, edits: &[Edit]) {
    {
        let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
        for (key, value) in edits {
            let result = match value {
                Some(value) => prefs.set(key, value),
                None => prefs.reset(key),
            };
            if let Err(err) = result {
                tracing::warn!(target: "regia_editor", "quick settings: {key}: {err}");
            }
        }
    }
    crate::editor_prefs::apply_prefs(Some(ctx), world);
    crate::editor_prefs::persist_prefs(world);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_labels_round_to_whole_numbers() {
        let labels: Vec<String> = UI_SCALES.iter().map(|s| percent(*s)).collect();
        assert_eq!(labels, ["100", "125", "150", "200"]);
    }
}
