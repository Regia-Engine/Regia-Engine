// SPDX-License-Identifier: MPL-2.0
//! The panel resource: registrations, edits, presets and per-game save.

use std::collections::BTreeMap;
use std::path::Path;

use regia_app::prelude::*;
use regia_render::{RenderSettings, TimeOfDay};
use serde_json::{Value, json};

use super::bind;
use super::edit;
use super::error::{SettingsPanelError, codes};
use super::model::{
    ControlFields, ExtraControl, ExtraTab, FrameCap, MoodPreset, SettingsDocument, SoundFields, WaterFields,
    builtin_moods, check_extension_id, is_builtin_tab,
};
use super::nav::{self, InputDevice, NavEffect, SettingsNavInput};
use super::persist;

/// Publishes between two attempts to save after one failed (about two seconds at 60 Hz): a full disk
/// is not written to every frame.
const SAVE_RETRY_TICKS: u32 = 120;

/// Publishes between two saves while every publish brings an edit (a slider drag): a save waits for
/// the disk. The first publish without an edit saves at once.
const SAVE_DRAG_TICKS: u32 = 30;

/// Where per-game files are written. `None` keeps them in memory (tests and wasm).
#[derive(Resource, Clone, Debug, Default)]
pub struct SettingsPanelDir {
    /// Directory of `{game_id}.panel.ron` files.
    pub dir: Option<std::path::PathBuf>,
}

/// Viewport the panel lays out against, in UI pixels.
#[derive(Resource, Clone, Copy, Debug)]
pub struct SettingsViewport {
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl Default for SettingsViewport {
    fn default() -> Self {
        Self {
            width: 1920.0,
            height: 1080.0,
        }
    }
}

/// A game-supplied writer for settings that live outside `regia_ui` (audio, water, input, display).
#[derive(Resource)]
pub struct SettingsHostBridge {
    /// Copies the document onto host resources. Called after the render fields are applied.
    pub apply: fn(&mut World, &SettingsDocument),
    /// Fills unset audio, water, input and display fields from the live resources.
    pub pull: fn(&mut World),
}

/// Asks the game for something the panel does not do itself.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub enum SettingsPanelRequest {
    /// Open the existing rebind panel. Rebinding is not duplicated here.
    OpenRebind,
    /// The player closed the settings panel.
    Closed,
}

/// In-game settings for one game: builtin tabs, moods, extra tabs and the sandbox flag.
#[derive(Resource, Clone, Debug)]
pub struct SettingsPanel {
    doc: SettingsDocument,
    moods: Vec<MoodPreset>,
    extra_tabs: BTreeMap<String, ExtraTab>,
    sandbox_offered: bool,
    open: bool,
    focus: usize,
    last_device: InputDevice,
    seeded: bool,
    host_pulled: bool,
    /// The document has values the renderer and the host do not have yet.
    dirty: bool,
    /// The document holds edits its file does not.
    unsaved: bool,
    /// Publishes left before the next save attempt.
    save_wait: u32,
    /// The last save attempt failed (its warning is logged once, not per attempt).
    save_failed: bool,
    /// The open game's file was read, was found absent, or was written by this panel. Until then a
    /// save must not replace it.
    file_known: bool,
    reinforce: u8,
    structure_gen: u64,
    value_gen: u64,
    reseed_graphics: bool,
    memory: BTreeMap<String, String>,
}

impl Default for SettingsPanel {
    fn default() -> Self {
        Self {
            doc: SettingsDocument::default(),
            moods: builtin_moods(),
            extra_tabs: BTreeMap::new(),
            sandbox_offered: false,
            open: false,
            focus: 0,
            last_device: InputDevice::Keyboard,
            seeded: false,
            host_pulled: false,
            dirty: false,
            unsaved: false,
            save_wait: 0,
            save_failed: false,
            file_known: false,
            reinforce: 0,
            structure_gen: 1,
            value_gen: 1,
            reseed_graphics: false,
            memory: BTreeMap::new(),
        }
    }
}

impl SettingsPanel {
    /// The document the tabs edit.
    pub fn document(&self) -> &SettingsDocument {
        &self.doc
    }

    /// Game id of the open document.
    pub fn game_id(&self) -> &str {
        &self.doc.game_id
    }

    /// Whether the panel is on screen.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Shows the panel.
    pub fn open(&mut self) {
        if !self.open {
            self.open = true;
            self.structure_gen = self.structure_gen.wrapping_add(1);
        }
    }

    /// Hides the panel. Values stay loaded.
    pub fn close(&mut self) {
        if self.open {
            self.open = false;
            self.structure_gen = self.structure_gen.wrapping_add(1);
        }
    }

    /// Device that last navigated the panel.
    pub fn last_device(&self) -> InputDevice {
        self.last_device
    }

    /// Id of the focused target, when the target list is non-empty.
    pub fn focus_id(&self) -> Option<String> {
        self.target_list().get(self.focus).map(|target| target.id.clone())
    }

    /// Target ids in navigation order.
    pub fn targets(&self) -> Vec<String> {
        self.target_list().into_iter().map(|target| target.id).collect()
    }

    /// Shows or hides the sandbox toggle. The stored flag is kept either way.
    pub fn offer_sandbox(&mut self, offered: bool) {
        if self.sandbox_offered != offered {
            self.sandbox_offered = offered;
            self.structure_gen = self.structure_gen.wrapping_add(1);
        }
    }

    /// Whether the sandbox toggle is on the panel.
    pub fn sandbox_offered(&self) -> bool {
        self.sandbox_offered
    }

    /// Registers an extra tab. The same id replaces the previous definition. Values already
    /// stored for that id are kept.
    pub fn register_tab(&mut self, tab: ExtraTab) -> Result<(), SettingsPanelError> {
        check_extension_id(&tab.id)?;
        if is_builtin_tab(&tab.id) {
            return Err(SettingsPanelError::new(
                codes::UNKNOWN_TAB,
                format!("`{}` is a builtin tab", tab.id),
            ));
        }
        let mut seen = BTreeMap::new();
        for control in &tab.controls {
            check_extension_id(&control.id)?;
            if seen.insert(control.id.clone(), ()).is_some() {
                return Err(SettingsPanelError::new(
                    codes::BAD_VALUE,
                    format!("duplicate control `{}`", control.id),
                ));
            }
        }
        self.extra_tabs.insert(tab.id.clone(), tab);
        self.structure_gen = self.structure_gen.wrapping_add(1);
        Ok(())
    }

    /// Registers a mood. Builtin ids cannot be replaced.
    pub fn register_mood(&mut self, mood: MoodPreset) -> Result<(), SettingsPanelError> {
        check_extension_id(&mood.id)?;
        if self
            .moods
            .iter()
            .any(|existing| existing.id == mood.id && is_builtin_mood(&existing.id))
        {
            return Err(SettingsPanelError::new(
                codes::BAD_VALUE,
                format!("`{}` is a builtin mood", mood.id),
            ));
        }
        if let Some(slot) = self.moods.iter_mut().find(|existing| existing.id == mood.id) {
            *slot = mood;
        } else {
            self.moods.push(mood);
        }
        self.structure_gen = self.structure_gen.wrapping_add(1);
        Ok(())
    }

    /// Saves the open game and loads `game_id`. A missing file starts from defaults. The loaded
    /// values reach the renderer and the host on the next frame.
    ///
    /// The open game is saved when it has unsaved edits, or when it was filled from the live settings
    /// and nothing is stored for it yet: an untouched document never replaces a stored one.
    ///
    /// A file this panel never read is not replaced: edits made before the first load of a game
    /// that already has a file are dropped with a warning, and the file stays. On an error the open
    /// document stays, and so does the file that could not be read or written.
    ///
    /// Registrations (extra tabs, moods, the sandbox offer) stay: the game registers those
    /// every launch. Only values move with the file.
    pub fn switch_game(&mut self, game_id: &str, dir: Option<&Path>) -> Result<(), SettingsPanelError> {
        let first_save =
            self.seeded && matches!(persist::load_text(dir, &self.memory, &self.doc.game_id), Ok(None));
        if self.unsaved || first_save {
            if self.covers_unread_file(dir)? {
                tracing::warn!(
                    game_id = %self.doc.game_id,
                    "settings edits made before the game's file was loaded are dropped; the file is kept"
                );
            } else {
                self.flush(dir)?;
            }
        }
        let mut doc = SettingsDocument::for_game(game_id)?;
        let mut seeded = false;
        if let Some(text) = persist::load_text(dir, &self.memory, game_id)? {
            persist::import_ron(&mut doc, &text)?;
            self.memory.insert(game_id.to_owned(), text);
            seeded = true;
        }
        self.doc = doc;
        self.seeded = seeded;
        self.focus = 0;
        // Loaded values still have to reach the renderer and the host; they are already saved.
        self.dirty = seeded;
        self.unsaved = false;
        self.save_wait = 0;
        self.save_failed = false;
        self.file_known = dir.is_some();
        self.reinforce = 0;
        self.reseed_graphics = false;
        self.host_pulled = false;
        self.structure_gen = self.structure_gen.wrapping_add(1);
        Ok(())
    }

    /// Fills still-unset sound, look, display and water fields from the host. Does not mark the
    /// document dirty and does not save.
    pub fn pull_host_unset(
        &mut self,
        sound: &SoundFields,
        controls: &ControlFields,
        vsync: Option<bool>,
        frame_cap: FrameCap,
        water: &WaterFields,
    ) {
        let before = self.doc.clone();
        fill_option(&mut self.doc.sound.master, sound.master);
        fill_option(&mut self.doc.sound.music, sound.music);
        fill_option(&mut self.doc.sound.sfx, sound.sfx);
        fill_option(&mut self.doc.sound.voice, sound.voice);
        fill_option(&mut self.doc.sound.ambience, sound.ambience);
        fill_option(&mut self.doc.sound.mute_master, sound.mute_master);
        fill_option(&mut self.doc.sound.mute_music, sound.mute_music);
        fill_option(&mut self.doc.sound.mute_sfx, sound.mute_sfx);
        fill_option(&mut self.doc.sound.mute_voice, sound.mute_voice);
        fill_option(&mut self.doc.sound.mute_ambience, sound.mute_ambience);
        fill_option(&mut self.doc.controls.sensitivity, controls.sensitivity);
        fill_option(&mut self.doc.controls.invert_y, controls.invert_y);
        fill_option(&mut self.doc.graphics.vsync, vsync);
        if matches!(self.doc.graphics.frame_cap, FrameCap::Leave) && !matches!(frame_cap, FrameCap::Leave) {
            self.doc.graphics.frame_cap = frame_cap;
        }
        fill_option(&mut self.doc.water.enabled, water.enabled);
        fill_option(&mut self.doc.water.tier, water.tier.clone());
        fill_option(&mut self.doc.water.ocean_draw, water.ocean_draw);
        fill_option(&mut self.doc.water.underwater, water.underwater);
        fill_option(&mut self.doc.water.shore, water.shore);
        fill_option(&mut self.doc.water.wake, water.wake);
        fill_option(&mut self.doc.water.dry_half_life_s, water.dry_half_life_s);
        if self.doc != before {
            self.value_gen = self.value_gen.wrapping_add(1);
        }
    }

    /// RON text of the open document, for a wasm host to store.
    pub fn export_ron(&self) -> Result<String, SettingsPanelError> {
        persist::export_ron(&self.doc)
    }

    /// Replaces the open document's values from RON text. The game id is kept.
    pub fn import_ron(&mut self, text: &str) -> Result<(), SettingsPanelError> {
        persist::import_ron(&mut self.doc, text)?;
        self.seeded = true;
        self.mark_edited();
        // The host supplied the whole document, so it may replace the file.
        self.file_known = true;
        self.structure_gen = self.structure_gen.wrapping_add(1);
        Ok(())
    }

    /// Reads `path` (`panel`, `panel.light.hour`, `light.hour`).
    pub fn get_path(&self, path: &str) -> Result<Value, SettingsPanelError> {
        self.doc.get_path(path)
    }

    /// Writes `path` and returns the stored value.
    pub fn set_path(&mut self, path: &str, value: &Value) -> Result<Value, SettingsPanelError> {
        let extra = self.extra_map();
        let tabs = self.tab_ids();
        let moods = self.mood_ids();
        edit::set_path(&mut self.doc, path, value, &extra, &tabs, &moods)?;
        self.after_write(path);
        self.doc.get_path(path)
    }

    /// Applies a quality tier or a mood. `kind` is `quality` or `mood`.
    pub fn apply_preset(&mut self, kind: &str, id: &str) -> Result<Value, SettingsPanelError> {
        match kind {
            "quality" => {
                self.set_path("quality.tier", &json!(id))?;
            }
            "mood" => {
                self.set_path("active_mood", &json!(id))?;
            }
            _ => {
                return Err(SettingsPanelError::new(
                    codes::BAD_PARAMS,
                    "kind is \"quality\" or \"mood\"",
                ));
            }
        }
        Ok(json!({
            "kind": kind,
            "id": id,
            "quality_tier": self.doc.quality_tier,
            "active_mood": self.doc.active_mood,
            "light": self.doc.get_path("light").unwrap_or(Value::Null),
        }))
    }

    /// Tabs, moods and the sandbox flag for `settings.list_tabs`.
    pub fn list_json(&self) -> Value {
        let tabs: Vec<Value> = self
            .tab_pairs()
            .into_iter()
            .map(|(id, title)| {
                json!({
                    "id": id,
                    "title": title,
                    "builtin": is_builtin_tab(&id),
                })
            })
            .collect();
        let moods: Vec<Value> = self
            .moods
            .iter()
            .map(|mood| json!({ "id": mood.id, "name": mood.name }))
            .collect();
        json!({
            "game_id": self.doc.game_id,
            "active_tab": self.doc.active_tab,
            "sandbox_offered": self.sandbox_offered,
            "sandbox": self.doc.sandbox,
            "tabs": tabs,
            "moods": moods,
        })
    }

    /// Applies `input` from `device`.
    pub fn navigate(
        &mut self,
        device: InputDevice,
        input: SettingsNavInput,
    ) -> Result<NavEffect, SettingsPanelError> {
        self.last_device = device;
        let before_tab = self.doc.active_tab.clone();
        let list = self.target_list();
        let extra = self.extra_map();
        let effect = nav::apply_targets(&mut self.doc, &list, &mut self.focus, &input, &extra)?;
        if self.doc.active_tab != before_tab {
            let wanted = format!("tab:{}", self.doc.active_tab);
            if let Some(index) = list.iter().position(|target| target.id == wanted) {
                self.focus = index;
            }
            // The open tab is part of the stored document.
            self.unsaved = true;
            self.structure_gen = self.structure_gen.wrapping_add(1);
        }
        if matches!(effect, NavEffect::Edited) {
            let activated = matches!(input, SettingsNavInput::Activate | SettingsNavInput::Point { .. });
            if activated && let Some(id) = nav::mood_of(&list, self.focus) {
                self.write_mood(id);
            }
            if list.get(self.focus).is_some_and(
                |target| matches!(&target.role, nav::TargetRole::Control(row) if row.path == "quality.tier"),
            ) {
                self.reseed_graphics = true;
            }
            self.mark_edited();
            self.value_gen = self.value_gen.wrapping_add(1);
        }
        Ok(effect)
    }

    pub(crate) fn structure_gen(&self) -> u64 {
        self.structure_gen
    }

    pub(crate) fn value_gen(&self) -> u64 {
        self.value_gen
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn reseed_pending(&self) -> bool {
        self.reseed_graphics
    }

    pub(crate) fn host_pulled(&self) -> bool {
        self.host_pulled
    }

    pub(crate) fn mark_host_pulled(&mut self) {
        self.host_pulled = true;
    }

    pub(crate) fn seed_from(&mut self, settings: &RenderSettings, time: &TimeOfDay) {
        if self.seeded {
            return;
        }
        bind::pull_unset(&mut self.doc, settings, time);
        self.seeded = true;
    }

    pub(crate) fn reseed_graphics_from(&mut self, settings: &RenderSettings, time: &TimeOfDay) {
        if !self.reseed_graphics {
            return;
        }
        bind::pull_unset(&mut self.doc, settings, time);
        self.reseed_graphics = false;
        self.value_gen = self.value_gen.wrapping_add(1);
    }

    pub(crate) fn wants_apply(&self) -> bool {
        self.dirty || self.reinforce > 0
    }

    pub(crate) fn note_applied(&mut self, from_dirty: bool) {
        if from_dirty {
            self.dirty = false;
            self.reinforce = 1;
        } else {
            self.reinforce = 0;
        }
    }

    /// Whether [`Self::save_tick`] has anything to do.
    pub(crate) fn save_pending(&self) -> bool {
        self.unsaved || self.save_wait > 0
    }

    /// One publish's share of saving: writes unsaved edits, at most every [`SAVE_DRAG_TICKS`]
    /// publishes while `edited` stays true. After a failure it keeps the edits and tries again every
    /// [`SAVE_RETRY_TICKS`] publishes.
    pub(crate) fn save_tick(&mut self, dir: Option<&Path>, edited: bool) {
        self.save_wait = self.save_wait.saturating_sub(1);
        if !self.unsaved || self.save_wait > 0 && (edited || self.save_failed) {
            return;
        }
        self.save_wait = SAVE_DRAG_TICKS;
        if let Err(err) = self.flush(dir) {
            if !self.save_failed {
                tracing::warn!(%err, "settings panel save failed; the edits are kept and the save is retried");
            }
            self.save_failed = true;
            self.save_wait = SAVE_RETRY_TICKS;
        }
    }

    fn mark_edited(&mut self) {
        self.dirty = true;
        self.unsaved = true;
    }

    /// Whether a save into `dir` would replace a file this panel never read.
    fn covers_unread_file(&self, dir: Option<&Path>) -> Result<bool, SettingsPanelError> {
        match dir {
            Some(dir) if !self.file_known => persist::file_exists(dir, &self.doc.game_id),
            _ => Ok(false),
        }
    }

    /// Saves the open document. Refused when it would replace a file this panel never read.
    pub(crate) fn flush(&mut self, dir: Option<&Path>) -> Result<(), SettingsPanelError> {
        if self.covers_unread_file(dir)? {
            return Err(SettingsPanelError::new(
                codes::IO,
                format!(
                    "`{}` already has a settings file that was not loaded; switch_game loads it",
                    self.doc.game_id
                ),
            ));
        }
        let text = persist::export_ron(&self.doc)?;
        let game_id = self.doc.game_id.clone();
        persist::store_text(dir, &mut self.memory, &game_id, &text)?;
        self.file_known |= dir.is_some();
        self.unsaved = false;
        self.save_failed = false;
        Ok(())
    }

    fn after_write(&mut self, path: &str) {
        let normalized = path.trim().trim_start_matches('.').trim_start_matches("panel.");
        if normalized == "quality.tier"
            || (normalized.ends_with(".tier") && normalized.starts_with("quality"))
        {
            self.reseed_graphics = true;
        }
        if normalized == "active_mood"
            && let Some(id) = self.doc.active_mood.clone()
        {
            self.write_mood(&id);
        }
        if normalized == "active_tab" {
            self.structure_gen = self.structure_gen.wrapping_add(1);
        }
        self.mark_edited();
        self.value_gen = self.value_gen.wrapping_add(1);
    }

    fn write_mood(&mut self, id: &str) {
        if let Some(mood) = self.moods.iter().find(|mood| mood.id == id).cloned() {
            mood.write_into(&mut self.doc.light);
            self.doc.active_mood = Some(mood.id);
        }
    }

    fn extra_map(&self) -> BTreeMap<String, Vec<ExtraControl>> {
        self.extra_tabs
            .iter()
            .map(|(id, tab)| (id.clone(), tab.controls.clone()))
            .collect()
    }

    fn tab_ids(&self) -> Vec<String> {
        self.tab_pairs().into_iter().map(|(id, _)| id).collect()
    }

    pub(crate) fn tab_pairs(&self) -> Vec<(String, String)> {
        super::rows::tab_list(
            self.extra_tabs
                .iter()
                .map(|(id, tab)| (id.as_str(), tab.title.as_str())),
        )
    }

    pub(crate) fn moods(&self) -> &[MoodPreset] {
        &self.moods
    }

    pub(crate) fn active_extra_controls(&self) -> Option<Vec<ExtraControl>> {
        self.extra_tabs
            .get(&self.doc.active_tab)
            .map(|tab| tab.controls.clone())
    }

    fn mood_ids(&self) -> Vec<String> {
        self.moods.iter().map(|mood| mood.id.clone()).collect()
    }

    fn target_list(&self) -> Vec<nav::Target> {
        let tabs = self.tab_pairs();
        let extra = self.extra_tabs.get(&self.doc.active_tab);
        nav::targets(&self.doc, &tabs, &self.moods, extra, self.sandbox_offered)
    }
}

fn is_builtin_mood(id: &str) -> bool {
    builtin_moods().iter().any(|mood| mood.id == id)
}

fn fill_option<T>(slot: &mut Option<T>, value: Option<T>) {
    if slot.is_none() {
        *slot = value;
    }
}
