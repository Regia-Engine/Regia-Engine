// SPDX-License-Identifier: MPL-2.0
//! The level a play session starts from (ADR-13224).
//!
//! - **Open level** (the default): play copies the edit world, unsaved edits included
//!   ([`crate::pie`]).
//! - **Default level**: the project's `[project] startup_level` (relative to `assets/`), read from
//!   disk into the play world. When the project has none, the default-level dialog lists the
//!   project's levels; the one picked is saved as `startup_level` (a project setting: written to
//!   `Regia.toml`, never on the undo stack) and the play request that asked for it goes ahead.
//! - **Picked level**: one level file of the project, read from disk.
//!
//! A default or picked level that is the open level plays the edit world, so unsaved edits are
//! never skipped. The toolbar's choice is [`PlayTargetChoice`] (view state: never on the undo stack,
//! never saved with the level); `editor.play { level }` overrides it for one session.

use std::path::{Component, Path, PathBuf};

use crate::engine::ecs::prelude::*;
use crate::pie::{PieRequest, PlayOptions};

/// Which level a play session starts from (`editor.play { level }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayLevel {
    /// The open level: a copy of the edit world.
    #[default]
    Open,
    /// The project's default level (`[project] startup_level`).
    Default,
    /// The level in [`PlayTargetChoice::picked`].
    Picked,
}

impl PlayLevel {
    /// Stable name for the protocol (`open`, `default`, `picked`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Default => "default",
            Self::Picked => "picked",
        }
    }
}

/// The play toolbar's level choice (edit-world view state).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayTargetChoice {
    /// The level Play, Simulate and the Play menu start from unless a request names its own.
    pub level: PlayLevel,
    /// The picked level, relative to `assets/` (`/` separated).
    pub picked: Option<String>,
}

/// The default-level dialog (edit-world view state).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultLevelDialog {
    /// Whether the dialog shows.
    pub open: bool,
    /// The level selected in the list, relative to `assets/`.
    pub selected: Option<String>,
    /// The play request waiting for a default level; queued once one is saved.
    pub play_after: Option<PlayOptions>,
    /// The last save failure, shown in the dialog.
    pub error: Option<String>,
}

/// Agent and panel error codes of the play target.
pub mod codes {
    /// `level: "default"` (or the toolbar's Default level) with no project open or no
    /// `[project] startup_level` set.
    pub const NO_DEFAULT: &str = "play_level_no_default";
    /// `level` is not `open`, `default` or a level path under `assets/` (`.level.ron` or
    /// `.level.d`).
    pub const INVALID: &str = "play_level_invalid";
    /// The level path names no level file or folder.
    pub const NOT_FOUND: &str = "play_level_not_found";
}

/// Why a play target cannot be played.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetError {
    /// One of [`codes`].
    pub code: &'static str,
    /// What is wrong, for people.
    pub message: String,
}

impl TargetError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// `rel` as a level path under `<root>/assets/`: `/` or `\` separated, no absolute path, drive
/// prefix or `..`, ending in `.level.ron` (a file) or `.level.d` (a folder) that exists.
///
/// # Errors
///
/// [`codes::INVALID`] for a path that leaves `assets/` or is not a level; [`codes::NOT_FOUND`]
/// when nothing is there.
pub fn level_path(root: &Path, rel: &str) -> Result<PathBuf, TargetError> {
    let rel = rel.trim().replace('\\', "/");
    let rel = rel.trim_end_matches('/');
    let escapes = rel.is_empty()
        || rel.starts_with('/')
        || Path::new(rel)
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir));
    if escapes {
        return Err(TargetError::new(
            codes::INVALID,
            format!("`{rel}` is not a path under assets/"),
        ));
    }
    let dir_level = rel.ends_with(regia_scene::level_dir::LEVEL_DIR_SUFFIX);
    if !dir_level && !rel.ends_with(".level.ron") {
        return Err(TargetError::new(
            codes::INVALID,
            format!(
                "`{rel}` is not a level (.level.ron or {})",
                regia_scene::level_dir::LEVEL_DIR_SUFFIX
            ),
        ));
    }
    let path = root.join("assets").join(rel);
    let there = if dir_level { path.is_dir() } else { path.is_file() };
    if there {
        Ok(path)
    } else {
        Err(TargetError::new(
            codes::NOT_FOUND,
            format!("assets/{rel} does not exist"),
        ))
    }
}

/// The `[project] startup_level` text of `<root>/Regia.toml` (`None` when unset or blank).
#[must_use]
pub fn default_level(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(regia_core::brand::project_manifest(root)?).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let rel = value.get("project")?.get("startup_level")?.as_str()?.trim();
    (!rel.is_empty()).then(|| rel.to_owned())
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
}

/// The level a request plays: its own, else the toolbar's.
#[must_use]
pub fn requested_level(world: &World, options: &PlayOptions) -> PlayLevel {
    options
        .level
        .or_else(|| {
            world
                .get_resource::<PlayTargetChoice>()
                .map(|choice| choice.level)
        })
        .unwrap_or_default()
}

/// Whether `path` is the open level's file.
fn is_open_level(world: &World, path: &Path) -> bool {
    let Some(open) = world
        .get_resource::<crate::level_io::OpenLevel>()
        .and_then(|open| open.path.clone())
    else {
        return false;
    };
    if open == path {
        return true;
    }
    match (open.canonicalize(), path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The level file `level` plays, read from disk; `None` plays the edit world (the open level, or a
/// default or picked level that is the open one).
///
/// # Errors
///
/// See [`codes`]: no default level, a picked path that is not a level under `assets/`, or one that
/// is gone.
pub fn resolve(world: &World, level: PlayLevel) -> Result<Option<PathBuf>, TargetError> {
    let rel = match level {
        PlayLevel::Open => return Ok(None),
        PlayLevel::Default => {
            let root = project_root(world)
                .ok_or_else(|| TargetError::new(codes::NO_DEFAULT, "no project is open"))?;
            default_level(&root).ok_or_else(|| {
                TargetError::new(
                    codes::NO_DEFAULT,
                    "the project has no default level ([project] startup_level)",
                )
            })?
        }
        PlayLevel::Picked => world
            .get_resource::<PlayTargetChoice>()
            .and_then(|choice| choice.picked.clone())
            .ok_or_else(|| TargetError::new(codes::INVALID, "no level is picked"))?,
    };
    let root = project_root(world).ok_or_else(|| TargetError::new(codes::NOT_FOUND, "no project is open"))?;
    let path = level_path(&root, &rel)?;
    Ok((!is_open_level(world, &path)).then_some(path))
}

/// Opens the default-level dialog instead of playing when `options` asks for the default level
/// and the project has none. Answers whether it did (the request then waits in
/// [`DefaultLevelDialog::play_after`]).
pub fn hold_for_default(world: &mut World, options: PlayOptions) -> bool {
    if requested_level(world, &options) != PlayLevel::Default
        || project_root(world).is_none_or(|root| default_level(&root).is_some())
    {
        return false;
    }
    let mut dialog = world.get_resource_or_insert_with::<DefaultLevelDialog>(Default::default);
    dialog.open = true;
    dialog.play_after = Some(options);
    dialog.error = None;
    true
}

/// Saves `rel` (relative to `assets/`) as the project's `[project] startup_level`, through the
/// project settings' validation and save. A project setting: written to `Regia.toml`, not undoable.
///
/// # Errors
///
/// No project, a path that is not a level under `assets/`, or the settings could not be read or
/// saved.
pub fn save_default_level(world: &mut World, rel: &str) -> Result<(), String> {
    let root = project_root(world).ok_or("no project is open")?;
    level_path(&root, rel).map_err(|e| e.message)?;
    let rel = rel.trim().replace('\\', "/");
    let mut state = crate::project_settings::ProjectSettingsState::default();
    state.load(&root)?;
    state.set_project_string("startup_level", &rel);
    state.save(&root)
}

/// The dialog's Save: saves the selection as the default level, closes the dialog and queues the
/// play request that waited for it. On failure the dialog stays open with the error.
pub fn confirm_default(world: &mut World) {
    let dialog = world
        .get_resource::<DefaultLevelDialog>()
        .cloned()
        .unwrap_or_default();
    let Some(rel) = dialog.selected.clone() else {
        return;
    };
    match save_default_level(world, &rel) {
        Ok(()) => {
            world.insert_resource(DefaultLevelDialog::default());
            if let Some(options) = dialog.play_after {
                world
                    .get_resource_or_insert_with::<crate::pie::PieRequests>(Default::default)
                    .push(PieRequest::PlayWith(options));
            }
        }
        Err(error) => {
            world
                .get_resource_or_insert_with::<DefaultLevelDialog>(Default::default)
                .error = Some(error);
        }
    }
}

/// The project's levels relative to `assets/`, without those under a hidden folder (the play copies
/// in `assets/.pie/` among them).
fn listed_levels(root: &Path) -> Vec<String> {
    let mut levels = crate::project_settings_ext::level_files(root);
    levels.retain(|rel| !rel.split('/').any(|part| part.starts_with('.')));
    levels
}

/// The project's levels and default level as the level menu and the default-level dialog show them.
/// Read when either opens (a walk of `assets/` and a read of `Regia.toml`) and reused while it stays
/// open, so a frame never walks the project.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayTargetListing {
    /// The project root the listing was read from.
    pub root: Option<PathBuf>,
    /// The project's levels relative to `assets/` (hidden folders left out).
    pub levels: Vec<String>,
    /// The project's `[project] startup_level` when the listing was read.
    pub default: Option<String>,
    /// The egui frame the listing was last shown on; `None` before the first read.
    pub shown: Option<u64>,
}

/// The listing for a menu or dialog drawn on egui frame `frame`: read again when nothing showed it
/// on the previous frame (it just opened) or the project changed, reused otherwise.
pub fn listing(world: &mut World, frame: u64) -> PlayTargetListing {
    let root = project_root(world);
    let mut cache = world.get_resource_or_insert_with::<PlayTargetListing>(Default::default);
    let reopened = cache.shown.is_none_or(|shown| frame.saturating_sub(shown) > 1);
    if reopened || cache.root != root {
        let _span = tracing::debug_span!("play_target_listing").entered();
        cache.levels = root.as_deref().map(listed_levels).unwrap_or_default();
        cache.default = root.as_deref().and_then(default_level);
        cache.root = root;
    }
    cache.shown = Some(frame);
    cache.clone()
}

/// The open level's path relative to `assets/`, when it is saved under it.
fn open_level_rel(world: &World, root: &Path) -> Option<String> {
    let path = world.get_resource::<crate::level_io::OpenLevel>()?.path.clone()?;
    let rel = path.strip_prefix(root.join("assets")).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// The toolbar label of the current choice.
fn choice_label(choice: &PlayTargetChoice) -> String {
    match choice.level {
        PlayLevel::Open => tr!("ed-play-target-open-level", "Open level"),
        PlayLevel::Default => tr!("ed-play-target-default-level", "Default level"),
        PlayLevel::Picked => choice
            .picked
            .clone()
            .unwrap_or_else(|| tr!("ed-play-target-pick", "Pick a level")),
    }
}

/// The play toolbar's level menu: Open level, Default level, and the project's levels to pick one.
/// Every entry is a focusable egui widget (Tab to the menu, Space/Enter to open it and pick).
/// Picking Default level in a project without one opens the default-level dialog.
pub fn toolbar_menu(ui: &mut egui::Ui, world: &mut World) {
    use crate::agent_parity::{
        PLAY_TARGET_DEFAULT, PLAY_TARGET_OPEN, PLAY_TARGET_PICKED, action_button_text,
    };
    let _span = tracing::trace_span!("play_target_menu").entered();
    let choice = world
        .get_resource::<PlayTargetChoice>()
        .cloned()
        .unwrap_or_default();
    let root = project_root(world);
    let mark = |on: bool| if on { "● " } else { "○ " };
    let response = ui.menu_button(format!("🗺 {}", choice_label(&choice)), |ui| {
        let mut picked: Option<PlayTargetChoice> = None;
        if action_button_text(
            ui,
            &PLAY_TARGET_OPEN,
            tr!(
                "ed-play-target-menu-open",
                "{ $mark }Open level",
                mark = mark(choice.level == PlayLevel::Open)
            ),
        )
        .on_hover_text(tr!(
            "ed-play-target-open-hint",
            "Play a copy of the level being edited, unsaved changes included"
        ))
        .clicked()
        {
            picked = Some(PlayTargetChoice {
                level: PlayLevel::Open,
                picked: choice.picked.clone(),
            });
        }
        let listed = listing(world, ui.ctx().cumulative_frame_nr());
        let default = listed.default.clone();
        let default_hint = default.as_ref().map_or_else(
            || {
                tr!(
                    "ed-play-target-no-default-hint",
                    "The project has no default level yet; you pick one next"
                )
            },
            |rel| {
                tr!(
                    "ed-play-target-default-hint",
                    "Play { $level } from disk",
                    level = rel.clone()
                )
            },
        );
        if action_button_text(
            ui,
            &PLAY_TARGET_DEFAULT,
            tr!(
                "ed-play-target-menu-default",
                "{ $mark }Default level",
                mark = mark(choice.level == PlayLevel::Default)
            ),
        )
        .on_hover_text(default_hint)
        .clicked()
        {
            picked = Some(PlayTargetChoice {
                level: PlayLevel::Default,
                picked: choice.picked.clone(),
            });
        }
        let levels = listed.levels;
        if !levels.is_empty() {
            ui.separator();
            ui.label(tr!("ed-play-target-pick-heading", "Play a level from disk:"));
            for rel in &levels {
                let on = choice.level == PlayLevel::Picked && choice.picked.as_deref() == Some(rel.as_str());
                if action_button_text(
                    ui,
                    &PLAY_TARGET_PICKED,
                    tr!(
                        "ed-play-target-menu-level",
                        "{ $mark }{ $level }",
                        mark = mark(on),
                        level = rel.clone()
                    ),
                )
                .clicked()
                {
                    picked = Some(PlayTargetChoice {
                        level: PlayLevel::Picked,
                        picked: Some(rel.clone()),
                    });
                }
            }
        }
        if let Some(next) = picked {
            let wants_dialog = next.level == PlayLevel::Default && default.is_none() && root.is_some();
            world.insert_resource(next);
            if wants_dialog {
                let mut dialog = world.get_resource_or_insert_with::<DefaultLevelDialog>(Default::default);
                dialog.open = true;
                dialog.error = None;
            }
            ui.close();
        }
    });
    response.response.on_hover_text(tr!(
        "ed-play-target-menu-hint",
        "The level Play and Simulate start from"
    ));
}

/// Draws the default-level dialog while it is open: the project's levels to select from (the
/// open level first when it is saved under `assets/`), Save, and Cancel. Keyboard: Tab through the
/// list and the buttons, Space/Enter to select or press; Escape cancels.
pub fn default_level_dialog(ctx: &egui::Context, world: &mut World) {
    use crate::agent_parity::{
        PLAY_TARGET_DIALOG_CANCEL, PLAY_TARGET_DIALOG_LEVEL, PLAY_TARGET_DIALOG_SAVE, action_button_text,
        action_enabled,
    };
    let Some(mut dialog) = world
        .get_resource::<DefaultLevelDialog>()
        .cloned()
        .filter(|d| d.open)
    else {
        return;
    };
    let _span = tracing::trace_span!("play_target_dialog").entered();
    let Some(root) = project_root(world) else {
        world.insert_resource(DefaultLevelDialog::default());
        return;
    };
    let mut levels = listing(world, ctx.cumulative_frame_nr()).levels;
    if let Some(open) = open_level_rel(world, &root) {
        levels.retain(|rel| *rel != open);
        levels.insert(0, open);
    }
    let mut save = false;
    let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let tokens = crate::theme::ui_tokens(ctx);
    egui::Window::new(tr!("ed-play-target-dialog-title", "Pick a default level"))
        .id(egui::Id::new("play-target-default-level"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(tr!(
                "ed-play-target-dialog-body",
                "This project has no default level. Pick the level Play starts from; it is saved as the project's default level (Project Settings ▸ Default level)."
            ));
            ui.add_space(ui.spacing().item_spacing.y);
            if levels.is_empty() {
                ui.colored_label(
                    tokens.muted,
                    tr!("ed-play-target-dialog-empty", "The project has no levels under assets/ yet; save a level first."),
                );
            }
            egui::ScrollArea::vertical()
                .id_salt("play-target-default-levels")
                .max_height(ui.spacing().interact_size.y * 10.0)
                .show(ui, |ui| {
                    for rel in &levels {
                        let on = dialog.selected.as_deref() == Some(rel.as_str());
                        let mark = if on { "● " } else { "○ " };
                        if action_button_text(
                            ui,
                            &PLAY_TARGET_DIALOG_LEVEL,
                            tr!("ed-play-target-dialog-level", "{ $mark }{ $level }", mark = mark, level = rel.clone()),
                        )
                        .clicked()
                        {
                            dialog.selected = Some(rel.clone());
                        }
                    }
                });
            if let Some(error) = &dialog.error {
                ui.colored_label(tokens.error, error.as_str());
            }
            ui.horizontal(|ui| {
                let label = if dialog.play_after.is_some() {
                    tr!("ed-play-target-dialog-save-play", "Save and play")
                } else {
                    tr!("ed-play-target-dialog-save", "Save as default")
                };
                if action_enabled(ui, dialog.selected.is_some(), &PLAY_TARGET_DIALOG_SAVE, Some(label)).clicked() {
                    save = true;
                }
                if action_button_text(
                    ui,
                    &PLAY_TARGET_DIALOG_CANCEL,
                    tr!("ed-play-target-dialog-cancel", "Cancel"),
                )
                .clicked()
                {
                    cancel = true;
                }
            });
        });
    if save {
        world.insert_resource(dialog);
        confirm_default(world);
    } else if cancel {
        cancel_dialog(world);
    } else {
        world.insert_resource(dialog);
    }
}

/// The dialog's Cancel: closes it, drops the waiting play request, and puts the toolbar back on the
/// open level when it was on the default level the project does not have.
pub fn cancel_dialog(world: &mut World) {
    world.insert_resource(DefaultLevelDialog::default());
    let missing = project_root(world).is_none_or(|root| default_level(&root).is_none());
    if missing
        && let Some(mut choice) = world.get_resource_mut::<PlayTargetChoice>()
        && choice.level == PlayLevel::Default
    {
        choice.level = PlayLevel::Open;
    }
}

/// `editor.play`'s `level` parameter: `open`, `default`, or a level path under `assets/` (which
/// becomes the toolbar's picked level). `None` when absent.
///
/// # Errors
///
/// See [`codes`]. A path is checked here; the default level is checked when it is resolved.
pub fn level_param(world: &mut World, params: &serde_json::Value) -> Result<Option<PlayLevel>, TargetError> {
    let Some(value) = params.get("level").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| TargetError::new(codes::INVALID, "`level` must be a string"))?;
    match text {
        "open" => Ok(Some(PlayLevel::Open)),
        "default" => Ok(Some(PlayLevel::Default)),
        path => {
            let root = project_root(world)
                .ok_or_else(|| TargetError::new(codes::NOT_FOUND, "no project is open"))?;
            level_path(&root, path)?;
            let mut choice = world.get_resource_or_insert_with::<PlayTargetChoice>(Default::default);
            choice.picked = Some(path.trim().replace('\\', "/"));
            Ok(Some(PlayLevel::Picked))
        }
    }
}

/// `editor.play`'s `level` answer: `{ target, path }` (`path` relative to `assets/`, `null` for the
/// open level or a target that is the open level).
#[must_use]
pub fn level_answer(world: &World, level: PlayLevel, played: Option<&Path>) -> serde_json::Value {
    let rel = played.and_then(|path| {
        let root = project_root(world)?;
        path.strip_prefix(root.join("assets"))
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
    });
    serde_json::json!({ "target": level.as_str(), "path": rel })
}

/// Reads `path` into the play world `world` (its bound layer definitions, placed levels and prefab
/// templates come along) and answers the level's id and scene: the template a play session spawns
/// in place of the edit world's snapshot.
///
/// # Errors
///
/// The level could not be read or parsed.
pub fn load_play_level(
    world: &mut World,
    path: &Path,
) -> Result<(regia_scene::level::LevelId, regia_scene::format::SceneFile), String> {
    let _span = tracing::info_span!("play_target_load").entered();
    let report = regia_framework::level_assets::load_level_source(world, path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let id = report
        .level
        .unwrap_or_else(|| regia_framework::level_assets::level_id_of(path));
    crate::level_io::preload_level_prefabs(world, &report.levels);
    let scene = world
        .get_resource::<regia_scene::level::LevelLibrary>()
        .and_then(|library| library.get(id))
        .map(|level| level.scene.clone())
        .ok_or_else(|| format!("{} did not load", path.display()))?;
    Ok((id, scene))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project(tag: &str, manifest_extra: &str) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir(tag);
        std::fs::create_dir_all(root.join("assets/levels/arena.level.d")).expect("dirs");
        std::fs::write(
            root.join("Regia.toml"),
            format!("[project]\nname = \"t\"\nid = \"com.example.t\"\n{manifest_extra}"),
        )
        .expect("manifest");
        std::fs::write(root.join("assets/levels/main.level.ron"), "()").expect("level");
        root
    }

    fn world_at(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        world
    }

    /// The level menu and the dialog walk `assets/` when they open, not on every frame they stay
    /// open: a level saved while the menu is open shows the next time it opens.
    #[test]
    fn the_level_listing_is_read_when_the_menu_opens_not_every_frame() {
        let root = project("play-target-listing", "");
        let mut world = world_at(&root);
        let first = listing(&mut world, 10);
        assert_eq!(
            first.levels,
            vec!["levels/arena.level.d", "levels/main.level.ron"]
        );
        assert_eq!(first.default, None);
        std::fs::write(root.join("assets/levels/late.level.ron"), "()").expect("level");
        std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname = \"t\"\nid = \"com.example.t\"\nstartup_level = \"levels/late.level.ron\"\n",
        )
        .expect("manifest");
        assert_eq!(
            listing(&mut world, 10),
            PlayTargetListing {
                shown: Some(10),
                ..first.clone()
            }
        );
        let open = listing(&mut world, 11);
        assert_eq!(open.levels.len(), 2, "still open: the listing is reused");
        assert_eq!(open.default, None);
        let reopened = listing(&mut world, 13);
        assert_eq!(
            reopened.levels,
            vec![
                "levels/arena.level.d",
                "levels/late.level.ron",
                "levels/main.level.ron"
            ]
        );
        assert_eq!(reopened.default.as_deref(), Some("levels/late.level.ron"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn level_paths_stay_under_assets_and_name_a_level() {
        let root = project("play-target-paths", "");
        assert_eq!(
            level_path(&root, "levels/main.level.ron"),
            Ok(root.join("assets/levels/main.level.ron"))
        );
        assert_eq!(
            level_path(&root, "levels\\arena.level.d"),
            Ok(root.join("assets/levels/arena.level.d"))
        );
        for bad in [
            "",
            "/etc/x.level.ron",
            "../x.level.ron",
            "levels/../../x.level.ron",
            "levels/main.ron",
        ] {
            assert_eq!(
                level_path(&root, bad).map_err(|e| e.code),
                Err(codes::INVALID),
                "{bad}"
            );
        }
        assert_eq!(
            level_path(&root, "levels/gone.level.ron").map_err(|e| e.code),
            Err(codes::NOT_FOUND)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_three_targets_resolve_to_the_edit_world_or_a_file() {
        let root = project(
            "play-target-resolve",
            "startup_level = \"levels/main.level.ron\"\n",
        );
        let mut world = world_at(&root);
        assert_eq!(
            resolve(&world, PlayLevel::Open),
            Ok(None),
            "the open level plays the edit world"
        );
        assert_eq!(
            resolve(&world, PlayLevel::Default),
            Ok(Some(root.join("assets/levels/main.level.ron")))
        );
        assert_eq!(
            resolve(&world, PlayLevel::Picked).map_err(|e| e.code),
            Err(codes::INVALID),
            "nothing picked"
        );
        world.insert_resource(PlayTargetChoice {
            level: PlayLevel::Picked,
            picked: Some("levels/arena.level.d".into()),
        });
        assert_eq!(
            resolve(&world, PlayLevel::Picked),
            Ok(Some(root.join("assets/levels/arena.level.d")))
        );
        // The default level that is open plays the edit world, unsaved edits included.
        world.insert_resource(crate::level_io::OpenLevel {
            id: regia_scene::level::LevelId(regia_core::id::Guid::from_u128(7)),
            path: Some(root.join("assets/levels/main.level.ron")),
        });
        assert_eq!(resolve(&world, PlayLevel::Default), Ok(None));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn separate_processes_play_a_copy_of_the_default_or_picked_level_file() {
        let root = project("play-target-copy", "startup_level = \"levels/main.level.ron\"\n");
        std::fs::write(root.join("assets/levels/main.level.ron"), "(name: \"main\")").expect("level");
        let mut world = world_at(&root);
        world.insert_resource(PlayTargetChoice {
            level: PlayLevel::Default,
            picked: None,
        });
        let (got_root, rel) = crate::pie_process::write_target_play_copy(&mut world).expect("copy");
        assert_eq!(got_root, root);
        assert!(
            rel.starts_with(".pie/play-") && rel.ends_with(".level.ron"),
            "{rel}"
        );
        let copy = root.join("assets").join(&rel);
        assert_eq!(
            std::fs::read_to_string(&copy).expect("read copy"),
            "(name: \"main\")",
            "the default level's file is copied, never played in place"
        );
        assert!(
            root.join("assets/levels/main.level.ron").is_file(),
            "the source stays"
        );
        assert_eq!(
            listed_levels(&root),
            vec![
                "levels/arena.level.d".to_string(),
                "levels/main.level.ron".to_string()
            ],
            "play copies are not offered as levels"
        );
        // A directory level has no one-file play copy.
        world.insert_resource(PlayTargetChoice {
            level: PlayLevel::Picked,
            picked: Some("levels/arena.level.d".into()),
        });
        assert_eq!(
            crate::pie_process::write_target_play_copy(&mut world)
                .map(|_| ())
                .map_err(|e| e.code),
            Err("pie_process_level_dir")
        );
        // The open level with no open level falls back to the edit-world save, which needs one.
        world.insert_resource(PlayTargetChoice::default());
        assert_eq!(
            crate::pie_process::write_target_play_copy(&mut world)
                .map(|_| ())
                .map_err(|e| e.code),
            Err("pie_process_no_level")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_level_param_takes_open_default_or_a_level_path() {
        let root = project("play-target-param", "");
        let mut world = world_at(&root);
        assert_eq!(level_param(&mut world, &json!({})), Ok(None));
        assert_eq!(
            level_param(&mut world, &json!({ "level": "open" })),
            Ok(Some(PlayLevel::Open))
        );
        assert_eq!(
            level_param(&mut world, &json!({ "level": "default" })),
            Ok(Some(PlayLevel::Default))
        );
        assert_eq!(
            level_param(&mut world, &json!({ "level": "levels/main.level.ron" })),
            Ok(Some(PlayLevel::Picked))
        );
        assert_eq!(
            world.resource::<PlayTargetChoice>().picked.as_deref(),
            Some("levels/main.level.ron"),
            "a path becomes the picked level"
        );
        assert_eq!(
            level_param(&mut world, &json!({ "level": 3 })).map_err(|e| e.code),
            Err(codes::INVALID)
        );
        assert_eq!(
            level_param(&mut world, &json!({ "level": "../x.level.ron" })).map_err(|e| e.code),
            Err(codes::INVALID)
        );
        assert_eq!(
            level_param(&mut world, &json!({ "level": "levels/gone.level.ron" })).map_err(|e| e.code),
            Err(codes::NOT_FOUND)
        );
        // No default set: resolving it is refused.
        assert_eq!(
            resolve(&world, PlayLevel::Default).map_err(|e| e.code),
            Err(codes::NO_DEFAULT)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn playing_the_missing_default_level_asks_for_one_saves_it_and_plays() {
        let root = project("play-target-dialog", "");
        let mut world = world_at(&root);
        let options = PlayOptions {
            level: Some(PlayLevel::Default),
            ..PlayOptions::default()
        };
        assert!(
            hold_for_default(&mut world, options),
            "no default: the dialog opens"
        );
        let dialog = world.resource::<DefaultLevelDialog>().clone();
        assert!(dialog.open);
        assert_eq!(dialog.play_after, Some(options));
        // Save does nothing until a level is selected.
        confirm_default(&mut world);
        assert!(world.resource::<DefaultLevelDialog>().open);
        world.resource_mut::<DefaultLevelDialog>().selected = Some("levels/main.level.ron".into());
        confirm_default(&mut world);
        assert!(
            !world.resource::<DefaultLevelDialog>().open,
            "saved: the dialog closes"
        );
        assert_eq!(default_level(&root).as_deref(), Some("levels/main.level.ron"));
        assert_eq!(
            world.resource::<crate::pie::PieRequests>().queue,
            vec![PieRequest::PlayWith(options)],
            "the waiting play request goes ahead"
        );
        // With a default set, nothing is held.
        assert!(!hold_for_default(&mut world, options));
        // Open-level play is never held.
        let _ = std::fs::write(
            root.join("Regia.toml"),
            "[project]\nname = \"t\"\nid = \"com.example.t\"\n",
        );
        assert!(!hold_for_default(&mut world, PlayOptions::default()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelling_the_dialog_drops_the_request_and_returns_to_the_open_level() {
        let root = project("play-target-cancel", "");
        let mut world = world_at(&root);
        world.insert_resource(PlayTargetChoice {
            level: PlayLevel::Default,
            picked: None,
        });
        assert!(hold_for_default(&mut world, PlayOptions::default()));
        cancel_dialog(&mut world);
        assert_eq!(
            *world.resource::<DefaultLevelDialog>(),
            DefaultLevelDialog::default()
        );
        assert_eq!(world.resource::<PlayTargetChoice>().level, PlayLevel::Open);
        assert!(
            world.get_resource::<crate::pie::PieRequests>().is_none(),
            "nothing queued"
        );
        assert_eq!(default_level(&root), None, "nothing saved");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_target_menu_and_dialog_are_keyboard_reachable_and_named() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let root = project("play-target-ui", "");
        let mut world = world_at(&root);
        let size = [1200.0, 600.0];
        // The toolbar menu: Tab reaches it by its label, Enter opens it, Tab and Enter pick Default.
        let ctx = egui::Context::default();
        let mut draw = |ui: &mut egui::Ui| {
            ui.horizontal(|ui| toolbar_menu(ui, &mut world));
        };
        tab_to(&ctx, size, "🗺 Open level", false, 4, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        tab_to(&ctx, size, "○ Default level", false, 6, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        assert_eq!(world.resource::<PlayTargetChoice>().level, PlayLevel::Default);
        assert!(
            world.resource::<DefaultLevelDialog>().open,
            "no default level: picking Default opens the dialog"
        );
        // The dialog: Tab to the level, Space selects it, Tab to Save, Enter saves.
        let ctx = egui::Context::default();
        let mut draw = |ui: &mut egui::Ui| default_level_dialog(ui.ctx(), &mut world);
        tab_to(&ctx, size, "○ levels/main.level.ron", false, 6, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Space, egui::Modifiers::NONE)],
            &mut draw,
        );
        tab_to(&ctx, size, "Save as default", false, 6, &mut draw);
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        drop(draw);
        assert!(
            !world.resource::<DefaultLevelDialog>().open,
            "saved: the dialog closes"
        );
        assert_eq!(default_level(&root).as_deref(), Some("levels/main.level.ron"));
        // Escape cancels a reopened dialog.
        world.insert_resource(DefaultLevelDialog {
            open: true,
            ..Default::default()
        });
        let ctx = egui::Context::default();
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            |ui| {
                default_level_dialog(ui.ctx(), &mut world);
            },
        );
        assert!(
            !world.resource::<DefaultLevelDialog>().open,
            "Escape closes the dialog"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
