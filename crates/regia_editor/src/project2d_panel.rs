// SPDX-License-Identifier: MPL-2.0
//! The Project Settings ▸ 2D section: edits the `[game2d]` table of `Regia.toml` through the same
//! write as `editor.project2d_set` ([`crate::project2d::write_game2d`]), so the panel and the agent
//! method refuse the same values and both leave one undo step per Apply.

use std::path::{Path, PathBuf};

use regia_2d::{Filter2d, GAME2D_KEYS, Game2dConfig, ScaleMode2d, UiResolution2d};
use serde_json::{Map, Value};

use crate::project2d::{Game2dEdit, read_game2d, write_game2d};

/// The section's state: the table as written, the edited draft, and the undo entries of its
/// writes.
#[derive(Debug, Default)]
pub struct Project2dPanel {
    /// The project root and manifest revision the draft was loaded at.
    loaded_for: Option<(PathBuf, u64)>,
    /// The table as the manifest has it.
    loaded: Game2dConfig,
    /// The table with the section's unapplied edits.
    draft: Game2dConfig,
    /// The sort layer names being typed, comma-separated.
    layers_text: String,
    /// The last write's result or refusal.
    message: String,
    /// Undo entries of the writes the section made; the shell moves them to the editor's undo
    /// stack ([`crate::project2d::push_game2d_undo`]).
    pub(crate) undo: Vec<Game2dEdit>,
}

impl Project2dPanel {
    /// Reloads the table when the project changed or the editor rewrote the manifest.
    fn reload(&mut self, root: &Path) {
        let revision = crate::closure_settings::manifest_revision();
        if self
            .loaded_for
            .as_ref()
            .is_some_and(|(r, rev)| r == root && *rev == revision)
        {
            return;
        }
        let loaded = match read_game2d(root) {
            Ok(config) => config,
            Err(e) => {
                self.message = e.to_string();
                Game2dConfig::default()
            }
        };
        self.layers_text = loaded.sort_layers.join(", ");
        self.draft = loaded.clone();
        self.loaded = loaded;
        self.loaded_for = Some((root.to_path_buf(), revision));
    }

    /// The draft's keys that differ from the manifest, as `editor.project2d_set` parameters
    /// (`null` for a key the draft returns to its default).
    #[must_use]
    pub fn changes(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for key in GAME2D_KEYS {
            let new = self.draft.key_value(key);
            if new != self.loaded.key_value(key) {
                let value = new
                    .and_then(|v| serde_json::to_value(v).ok())
                    .unwrap_or(Value::Null);
                out.insert(key.to_owned(), value);
            }
        }
        out
    }

    fn write(&mut self, root: &Path, changes: &Map<String, Value>, remove: bool) {
        match write_game2d(root, changes, remove) {
            Ok(write) => {
                if let Some(edit) = write.edit {
                    self.undo.push(edit);
                }
                self.message = tr!("ed-project2d-panel-saved", "Saved to Regia.toml.");
                self.loaded_for = None;
            }
            Err(e) => self.message = e.to_string(),
        }
    }
}

/// A combo box over `options` (value, label).
fn choice<T: PartialEq + Copy>(ui: &mut egui::Ui, id: &str, value: &mut T, options: &[(T, String)]) {
    let current = options
        .iter()
        .find(|(v, _)| v == value)
        .map(|(_, label)| label.clone())
        .unwrap_or_default();
    egui::ComboBox::from_id_salt(("project2d", id))
        .selected_text(current)
        .show_ui(ui, |ui| {
            for (option, label) in options {
                ui.selectable_value(value, *option, label.as_str());
            }
        });
}

/// A key with a derived default: a "Set" checkbox (off: the key is absent and derives its value)
/// and one drag field per component.
fn derived_floats<const N: usize>(ui: &mut egui::Ui, value: &mut Option<[f32; N]>, derived: [f32; N]) {
    ui.horizontal(|ui| {
        let mut set = value.is_some();
        if ui
            .checkbox(&mut set, tr!("ed-project2d-panel-set", "Set"))
            .changed()
        {
            *value = set.then_some(derived);
        }
        match value {
            Some(components) => {
                for component in components.iter_mut() {
                    ui.add(egui::DragValue::new(component).speed(0.1));
                }
            }
            None => {
                let shown: Vec<String> = derived.iter().map(|x| format!("{x}")).collect();
                ui.weak(shown.join(", "));
            }
        }
    });
}

/// The section's body, drawn inside Project Settings.
pub fn section(ui: &mut egui::Ui, root: &Path, panel: &mut Project2dPanel) {
    panel.reload(root);
    if !panel.loaded.present {
        ui.label(tr!(
            "ed-project2d-panel-not-2d",
            "This project has no [game2d] table, so it runs as a 3D project."
        ));
        if ui
            .button(tr!("ed-project2d-panel-make-2d", "Make this a 2D project"))
            .clicked()
        {
            panel.write(root, &Map::new(), false);
        }
        if !panel.message.is_empty() {
            ui.weak(&panel.message);
        }
        return;
    }
    let derived = tr!("ed-project2d-panel-derived", "Derived");
    let on = tr!("ed-project2d-panel-on", "On");
    let off = tr!("ed-project2d-panel-off", "Off");
    let toggles = [(None, derived.clone()), (Some(true), on), (Some(false), off)];
    let width = regia_2d::DEFAULT_VIEW_WIDTH_PX;
    egui::Grid::new("project2d_grid")
        .num_columns(2)
        .striped(true)
        .show(ui, |ui| {
            let draft = &mut panel.draft;
            ui.label(tr!("ed-project2d-panel-virtual-resolution", "Virtual resolution"));
            ui.horizontal(|ui| {
                let mut pixel_perfect = draft.virtual_resolution.is_some();
                if ui
                    .checkbox(
                        &mut pixel_perfect,
                        tr!("ed-project2d-panel-pixel-perfect", "Pixel-perfect"),
                    )
                    .changed()
                {
                    draft.virtual_resolution = pixel_perfect.then_some([320, 180]);
                }
                if let Some(size) = &mut draft.virtual_resolution {
                    for axis in size.iter_mut() {
                        ui.add(egui::DragValue::new(axis).range(1..=16384));
                    }
                }
            });
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-pixels-per-unit", "Pixels per unit"));
            ui.add(
                egui::DragValue::new(&mut draft.pixels_per_unit)
                    .range(0.001..=f32::MAX)
                    .speed(0.1),
            );
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-pixel-art", "Pixel art"));
            choice(ui, "pixel_art", &mut draft.pixel_art, &toggles);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-filter", "Filter"));
            let filters = [
                (None, derived.clone()),
                (
                    Some(Filter2d::Nearest),
                    tr!("ed-project2d-panel-nearest", "Nearest"),
                ),
                (Some(Filter2d::Linear), tr!("ed-project2d-panel-linear", "Linear")),
            ];
            choice(ui, "filter", &mut draft.filter, &filters);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-scale-mode", "Scale mode"));
            let modes = [
                (ScaleMode2d::Integer, tr!("ed-project2d-panel-integer", "Integer")),
                (
                    ScaleMode2d::Fractional,
                    tr!("ed-project2d-panel-fractional", "Fractional"),
                ),
            ];
            choice(ui, "scale_mode", &mut draft.scale_mode, &modes);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-smooth-scroll", "Smooth scroll"));
            ui.checkbox(&mut draft.smooth_scroll, tr!("ed-project2d-panel-on", "On"));
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-snap-sprites", "Snap sprites"));
            choice(ui, "snap_sprites", &mut draft.snap_sprites, &toggles);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-clear-color", "Clear color"));
            ui.color_edit_button_rgba_unmultiplied(&mut draft.clear_color);
            ui.end_row();

            ui.label(tr!(
                "ed-project2d-panel-sort-layers",
                "Sort layers (back to front)"
            ));
            if ui
                .add(crate::controls::floor_singleline(ui, &mut panel.layers_text).desired_width(260.0))
                .changed()
            {
                draft.sort_layers = panel
                    .layers_text
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .collect();
            }
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-grid", "Grid"));
            let grid = draft.grid(None);
            derived_floats(ui, &mut draft.grid, grid);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-gravity", "Gravity"));
            let gravity = {
                let mut unset = draft.clone();
                unset.gravity = None;
                unset.gravity()
            };
            derived_floats(ui, &mut draft.gravity, gravity);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-audio-range", "Audio range"));
            let range = {
                let mut unset = draft.clone();
                unset.audio_range = None;
                unset.audio_range(width)
            };
            let mut range_value = draft.audio_range.map(|r| [r]);
            derived_floats(ui, &mut range_value, [range]);
            draft.audio_range = range_value.map(|[r]| r);
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-lighting", "2D lighting"));
            ui.checkbox(&mut draft.lighting, tr!("ed-project2d-panel-on", "On"));
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-light-bands", "Light bands"));
            ui.add(egui::DragValue::new(&mut draft.light_bands).range(0..=64));
            ui.end_row();

            ui.label(tr!("ed-project2d-panel-ui-resolution", "UI resolution"));
            let uis = [
                (UiResolution2d::Window, tr!("ed-project2d-panel-window", "Window")),
                (
                    UiResolution2d::Virtual,
                    tr!("ed-project2d-panel-virtual", "Virtual"),
                ),
            ];
            choice(ui, "ui_resolution", &mut draft.ui_resolution, &uis);
            ui.end_row();
        });
    let changes = panel.changes();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !changes.is_empty(),
                egui::Button::new(tr!("ed-project2d-panel-apply", "Apply")),
            )
            .clicked()
        {
            panel.write(root, &changes, false);
        }
        if ui
            .add_enabled(
                !changes.is_empty(),
                egui::Button::new(tr!("ed-project2d-panel-revert", "Revert")),
            )
            .clicked()
        {
            panel.loaded_for = None;
        }
        if ui
            .button(tr!("ed-project2d-panel-remove", "Remove [game2d] table"))
            .clicked()
        {
            panel.write(root, &Map::new(), true);
        }
    });
    if !panel.message.is_empty() {
        ui.weak(&panel.message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_changes_name_only_the_edited_keys() {
        let root = regia_test_utils::unique_temp_dir("project2d-panel");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(
            root.join(regia_core::brand::MANIFEST_FILE),
            "[project]\nname = \"p\"\n\n[game2d]\nvirtual_resolution = [320, 180]\n",
        )
        .expect("manifest");
        let mut panel = Project2dPanel::default();
        panel.reload(&root);
        assert!(panel.changes().is_empty());
        panel.draft.lighting = true;
        panel.draft.virtual_resolution = None;
        let changes = panel.changes();
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes["lighting"], Value::Bool(true));
        assert_eq!(changes["virtual_resolution"], Value::Null);
        panel.write(&root, &changes, false);
        assert_eq!(panel.undo.len(), 1);
        let text = std::fs::read_to_string(root.join(regia_core::brand::MANIFEST_FILE)).expect("read");
        assert_eq!(text, "[project]\nname = \"p\"\n\n[game2d]\nlighting = true\n");
        let _ = std::fs::remove_dir_all(&root);
    }
}
