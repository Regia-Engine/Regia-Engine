// SPDX-License-Identifier: MPL-2.0
//! Per-game settings file. Native writes are a temp file plus rename. Wasm, and a panel with
//! no directory, keep the same bytes in memory.

use std::collections::BTreeMap;
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::error::{SettingsPanelError, codes};
use super::model::{
    ControlFields, DOCUMENT_VERSION, ExtraValue, GraphicsFields, LightFields, SettingsDocument, SoundFields,
    WaterFields, check_game_id,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FileBody {
    version: u32,
    game_id: String,
    active_tab: String,
    active_mood: Option<String>,
    sandbox: bool,
    quality_tier: Option<String>,
    graphics: GraphicsFields,
    light: LightFields,
    water: WaterFields,
    sound: SoundFields,
    controls: ControlFields,
    #[serde(default)]
    extra: BTreeMap<String, BTreeMap<String, ExtraValue>>,
}

impl From<&SettingsDocument> for FileBody {
    fn from(doc: &SettingsDocument) -> Self {
        Self {
            version: DOCUMENT_VERSION,
            game_id: doc.game_id.clone(),
            active_tab: doc.active_tab.clone(),
            active_mood: doc.active_mood.clone(),
            sandbox: doc.sandbox,
            quality_tier: doc.quality_tier.clone(),
            graphics: doc.graphics.clone(),
            light: doc.light.clone(),
            water: doc.water.clone(),
            sound: doc.sound.clone(),
            controls: doc.controls.clone(),
            extra: doc.extra.clone(),
        }
    }
}

/// RON text of the persisted fields.
pub fn export_ron(doc: &SettingsDocument) -> Result<String, SettingsPanelError> {
    ron::ser::to_string_pretty(&FileBody::from(doc), ron::ser::PrettyConfig::default())
        .map_err(|err| SettingsPanelError::new(codes::IO, format!("could not encode settings: {err}")))
}

/// Loads persisted fields onto `doc`, keeping `doc.game_id` (the id the caller asked for).
pub fn import_ron(doc: &mut SettingsDocument, text: &str) -> Result<(), SettingsPanelError> {
    let body: FileBody = ron::from_str(text)
        .map_err(|err| SettingsPanelError::new(codes::IO, format!("could not read settings: {err}")))?;
    if body.version != DOCUMENT_VERSION {
        return Err(SettingsPanelError::new(
            codes::BAD_VALUE,
            format!("settings file version {} is not {DOCUMENT_VERSION}", body.version),
        ));
    }
    let game_id = doc.game_id.clone();
    doc.active_tab = body.active_tab;
    doc.active_mood = body.active_mood;
    doc.sandbox = body.sandbox;
    doc.quality_tier = body.quality_tier;
    doc.graphics = body.graphics;
    doc.light = body.light;
    doc.water = body.water;
    doc.sound = body.sound;
    doc.controls = body.controls;
    doc.extra = body.extra;
    doc.game_id = game_id;
    doc.version = DOCUMENT_VERSION;
    Ok(())
}

/// File name for `game_id` inside the panel directory.
pub fn file_name(game_id: &str) -> Result<String, SettingsPanelError> {
    check_game_id(game_id)?;
    Ok(format!("{game_id}.panel.ron"))
}

/// Reads the game's file. `None` when the directory is unset or the file is absent.
pub fn load_text(
    dir: Option<&Path>,
    memory: &BTreeMap<String, String>,
    game_id: &str,
) -> Result<Option<String>, SettingsPanelError> {
    if let Some(text) = memory.get(game_id) {
        return Ok(Some(text.clone()));
    }
    let Some(dir) = dir else {
        return Ok(None);
    };
    let path = dir.join(file_name(game_id)?);
    read_file(&path)
}

/// Stores `text` in `memory` and, on a native directory, as an atomic file.
pub fn store_text(
    dir: Option<&Path>,
    memory: &mut BTreeMap<String, String>,
    game_id: &str,
    text: &str,
) -> Result<(), SettingsPanelError> {
    check_game_id(game_id)?;
    memory.insert(game_id.to_owned(), text.to_owned());
    let Some(dir) = dir else {
        return Ok(());
    };
    let path = dir.join(file_name(game_id)?);
    write_atomic(&path, text)
}

fn read_file(path: &Path) -> Result<Option<String>, SettingsPanelError> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        Ok(None)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(SettingsPanelError::new(
                codes::IO,
                format!("could not read {}: {err}", path.display()),
            )),
        }
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<(), SettingsPanelError> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (path, text);
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                SettingsPanelError::new(codes::IO, format!("could not create {}: {err}", parent.display()))
            })?;
        }
        let tmp = temp_path(path);
        std::fs::write(&tmp, text).map_err(|err| {
            SettingsPanelError::new(codes::IO, format!("could not write {}: {err}", tmp.display()))
        })?;
        std::fs::rename(&tmp, path).map_err(|err| {
            SettingsPanelError::new(codes::IO, format!("could not replace {}: {err}", path.display()))
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn temp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}
