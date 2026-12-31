// SPDX-License-Identifier: MPL-2.0
//! The settings document: builtin tabs, mood bundles, extra tabs and the sandbox flag.
//!
//! Values are the engine's existing fields. A `None` field is left alone until a pull fills
//! it or the player sets it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::error::{SettingsPanelError, codes};

/// Label font requested for the panel. The theme falls back when the face is not loaded.
pub const LABEL_FAMILY: &str = "Geist";
/// Digit font requested for slider and choice readouts.
pub const NUMBER_FAMILY: &str = "JetBrains Mono";

/// Document version written to the per-game file.
pub const DOCUMENT_VERSION: u32 = 1;

const MAX_ID_LEN: usize = 32;
const MAX_GAME_ID_LEN: usize = 64;

/// Builtin tab ids, in bar order.
pub const BUILTIN_TABS: &[(&str, &str)] = &[
    ("quality", "Quality"),
    ("graphics", "Graphics"),
    ("light", "Light"),
    ("water", "Water"),
    ("sound", "Sound"),
    ("controls", "Controls"),
];

/// How the player left the frame cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FrameCap {
    /// Do not write the engine's cap.
    #[default]
    Leave,
    /// No cap.
    Uncapped,
    /// Cap at this many frames per second (at least 1).
    Capped(u32),
}

/// One graphics field the panel can overlay on a quality tier.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct GraphicsFields {
    /// `RenderProfile::render_scale`, clamped to `0.25..=1` on write.
    pub render_scale: Option<f32>,
    /// `PostSettings::bloom` and the profile's bloom column.
    pub bloom: Option<bool>,
    /// `none`, `fxaa`, `taa`, `msaa4x` or `smaa`.
    pub anti_aliasing: Option<String>,
    /// `off`, `half_res`, `gtao_half` or `gtao_full`.
    pub ssao: Option<String>,
    /// `PostSettings::auto_exposure` and the profile column.
    pub auto_exposure: Option<bool>,
    /// `RenderProfile::volumetric_fog`.
    pub volumetric_fog: Option<bool>,
    /// `balanced`, `depth`, `baked`, or `profile` to clear a player override.
    pub gi_look: Option<String>,
    /// `PostSettings::exposure_ev`. Any finite value.
    pub exposure_ev: Option<f32>,
    /// `DisplaySettings::vsync`. `None` leaves the window alone.
    pub vsync: Option<bool>,
    /// `DisplaySettings::frame_cap`.
    pub frame_cap: FrameCap,
}

impl GraphicsFields {
    /// Drops the columns a quality tier rewrites, so the next apply shows that tier.
    pub fn clear_preset_columns(&mut self) {
        self.render_scale = None;
        self.bloom = None;
        self.anti_aliasing = None;
        self.ssao = None;
        self.auto_exposure = None;
        self.volumetric_fog = None;
        self.gi_look = None;
    }
}

/// Light, fog and colour-grade fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct LightFields {
    /// `TimeOfDay::hour`, wrapped into `0..24`.
    pub hour: Option<f32>,
    /// `TimeOfDay::day_of_year`, clamped to `1..=365`.
    pub day_of_year: Option<u16>,
    /// `TimeOfDay::latitude_deg`, clamped to `-89..=89`.
    pub latitude_deg: Option<f32>,
    /// `FogSettings::enabled`.
    pub fog_enabled: Option<bool>,
    /// `FogSettings::density` (1/metres). Negative values are refused.
    pub fog_density: Option<f32>,
    /// `FogSettings::color`, three finite components.
    pub fog_color: Option<[f32; 3]>,
    /// `ColorGrade::white_balance_kelvin`, clamped to the grade's `1667..=25000`.
    pub white_balance_kelvin: Option<f32>,
    /// `ColorGrade::tint`, clamped to `-1..=1`.
    pub tint: Option<f32>,
}

/// Water switches stored for `WaterSettings` when that resource exists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct WaterFields {
    /// `WaterSettings::enabled`.
    pub enabled: Option<bool>,
    /// `auto` (follow the preset), `low`, `high` or `ultra`.
    pub tier: Option<String>,
    /// `WaterSettings::ocean_draw`.
    pub ocean_draw: Option<bool>,
    /// `WaterSettings::underwater`.
    pub underwater: Option<bool>,
    /// `WaterSettings::shore`.
    pub shore: Option<bool>,
    /// `WaterSettings::wake`.
    pub wake: Option<bool>,
    /// `WaterSettings::dry_half_life_s`: seconds, `>= 0`, 0 = objects dry at once.
    #[serde(default)]
    pub dry_half_life_s: Option<f32>,
}

/// Linear bus volumes `0..=1` and mutes. The audio system converts with `20·log10`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct SoundFields {
    /// Master bus.
    pub master: Option<f32>,
    /// Music bus.
    pub music: Option<f32>,
    /// Effects bus.
    pub sfx: Option<f32>,
    /// Voice bus.
    pub voice: Option<f32>,
    /// Ambience bus.
    pub ambience: Option<f32>,
    /// Mute Master.
    pub mute_master: Option<bool>,
    /// Mute Music.
    pub mute_music: Option<bool>,
    /// Mute effects.
    pub mute_sfx: Option<bool>,
    /// Mute voice.
    pub mute_voice: Option<bool>,
    /// Mute ambience.
    pub mute_ambience: Option<bool>,
}

/// Look sensitivity and invert. Applied by the framework when look actions are configured.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ControlFields {
    /// `InputSettings::sensitivity`. Any finite value.
    pub sensitivity: Option<f32>,
    /// `InputSettings::invert_y`.
    pub invert_y: Option<bool>,
}

/// A value stored for an extra-tab control.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExtraValue {
    /// A toggle.
    Bool(bool),
    /// A slider position.
    Number(f32),
    /// The chosen option's id.
    Choice(String),
}

/// The persisted and edited settings for one game.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingsDocument {
    /// File version. Writers store [`DOCUMENT_VERSION`].
    pub version: u32,
    /// Sanitized game id this document belongs to.
    pub game_id: String,
    /// Open tab id.
    pub active_tab: String,
    /// Applied mood id, if the player picked one.
    pub active_mood: Option<String>,
    /// Sandbox flag. The panel only shows it when the game offers the toggle.
    pub sandbox: bool,
    /// `QualityTier::name`, when the player or a pull set one.
    pub quality_tier: Option<String>,
    /// Graphics overlays.
    pub graphics: GraphicsFields,
    /// Light, fog and grade.
    pub light: LightFields,
    /// Water switches.
    pub water: WaterFields,
    /// Bus volumes.
    pub sound: SoundFields,
    /// Look controls.
    pub controls: ControlFields,
    /// Extra-tab values, keyed by tab id then control id.
    pub extra: BTreeMap<String, BTreeMap<String, ExtraValue>>,
}

impl Default for SettingsDocument {
    fn default() -> Self {
        Self {
            version: DOCUMENT_VERSION,
            game_id: "default".to_owned(),
            active_tab: "quality".to_owned(),
            active_mood: None,
            sandbox: false,
            quality_tier: None,
            graphics: GraphicsFields::default(),
            light: LightFields::default(),
            water: WaterFields::default(),
            sound: SoundFields::default(),
            controls: ControlFields::default(),
            extra: BTreeMap::new(),
        }
    }
}

impl SettingsDocument {
    /// A new document for `game_id`.
    pub fn for_game(game_id: &str) -> Result<Self, SettingsPanelError> {
        check_game_id(game_id)?;
        Ok(Self {
            game_id: game_id.to_owned(),
            ..Self::default()
        })
    }

    /// JSON object of the fields a host and `settings.get` share.
    pub fn to_json(&self) -> Value {
        json!({
            "version": self.version,
            "game_id": self.game_id,
            "active_tab": self.active_tab,
            "active_mood": self.active_mood,
            "sandbox": self.sandbox,
            "quality": { "tier": self.quality_tier },
            "graphics": graphics_json(&self.graphics),
            "light": light_json(&self.light),
            "water": water_json(&self.water),
            "sound": sound_json(&self.sound),
            "controls": controls_json(&self.controls),
            "extra": extra_json(&self.extra),
        })
    }

    /// One field (`light.hour` or `panel.light.hour`), or the whole document when
    /// `path` is empty or `panel`.
    pub fn get_path(&self, path: &str) -> Result<Value, SettingsPanelError> {
        let rest = strip_panel(path);
        if rest.is_empty() {
            return Ok(self.to_json());
        }
        lookup(self, rest)
    }
}

/// A named bundle of light, fog and colour-grade values. No other render feature.
#[derive(Clone, Debug, PartialEq)]
pub struct MoodPreset {
    /// Stable id (`clear_noon`, or a game id matching the extra-tab rule).
    pub id: String,
    /// Label on the mood button.
    pub name: String,
    /// `TimeOfDay::hour`.
    pub hour: f32,
    /// `FogSettings::enabled`.
    pub fog_enabled: bool,
    /// `FogSettings::density`.
    pub fog_density: f32,
    /// `FogSettings::color`.
    pub fog_color: [f32; 3],
    /// `ColorGrade::white_balance_kelvin`.
    pub kelvin: f32,
    /// `ColorGrade::tint`.
    pub tint: f32,
}

impl MoodPreset {
    /// Writes this bundle into `light` and returns the mood id.
    pub fn write_into(&self, light: &mut LightFields) {
        light.hour = Some(self.hour);
        light.fog_enabled = Some(self.fog_enabled);
        light.fog_density = Some(self.fog_density);
        light.fog_color = Some(self.fog_color);
        light.white_balance_kelvin = Some(self.kelvin);
        light.tint = Some(self.tint);
    }
}

/// The six builtin moods. Games add more with `SettingsPanel::register_mood`.
pub fn builtin_moods() -> Vec<MoodPreset> {
    vec![
        MoodPreset {
            id: "clear_noon".into(),
            name: "Clear noon".into(),
            hour: 12.0,
            fog_enabled: false,
            fog_density: 0.0,
            fog_color: [0.70, 0.78, 0.90],
            kelvin: 6500.0,
            tint: 0.0,
        },
        MoodPreset {
            id: "dawn".into(),
            name: "Dawn".into(),
            hour: 6.4,
            fog_enabled: true,
            fog_density: 0.004,
            fog_color: [0.95, 0.62, 0.42],
            kelvin: 4500.0,
            tint: 0.05,
        },
        MoodPreset {
            id: "golden".into(),
            name: "Golden".into(),
            hour: 17.6,
            fog_enabled: true,
            fog_density: 0.003,
            fog_color: [0.98, 0.72, 0.40],
            kelvin: 3800.0,
            tint: 0.08,
        },
        MoodPreset {
            id: "dusk".into(),
            name: "Dusk".into(),
            hour: 18.5,
            fog_enabled: true,
            fog_density: 0.008,
            fog_color: [0.55, 0.40, 0.62],
            kelvin: 3200.0,
            tint: 0.04,
        },
        MoodPreset {
            id: "night".into(),
            name: "Night".into(),
            hour: 0.0,
            fog_enabled: true,
            fog_density: 0.006,
            fog_color: [0.20, 0.28, 0.48],
            kelvin: 9000.0,
            tint: -0.06,
        },
        MoodPreset {
            id: "overcast".into(),
            name: "Overcast".into(),
            hour: 12.0,
            fog_enabled: true,
            fog_density: 0.02,
            fog_color: [0.62, 0.64, 0.66],
            kelvin: 6500.0,
            tint: 0.0,
        },
    ]
}

/// Kind of control a game adds on an extra tab.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtraControlKind {
    /// A boolean.
    Toggle,
    /// A number from `min` to `max` in steps of `step` (`step <= 0` is continuous).
    Slider {
        /// Low end.
        min: f32,
        /// High end.
        max: f32,
        /// Step. `0` keeps every finite value inside the ends.
        step: f32,
    },
    /// One of `options`.
    Choice {
        /// Option ids, in order.
        options: Vec<String>,
    },
}

/// One control on an extra tab.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtraControl {
    /// Id, unique inside the tab.
    pub id: String,
    /// Label.
    pub label: String,
    /// Control kind.
    pub kind: ExtraControlKind,
}

/// A game-registered tab. Ids cannot collide with a builtin tab.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtraTab {
    /// Tab id.
    pub id: String,
    /// Title on the tab button.
    pub title: String,
    /// Controls, in order.
    pub controls: Vec<ExtraControl>,
}

/// Whether `id` is a builtin tab.
pub fn is_builtin_tab(id: &str) -> bool {
    BUILTIN_TABS.iter().any(|(tab, _)| *tab == id)
}

/// Extra-tab and mood ids: a lower-case letter, then up to 31 letters, digits or `_`.
pub fn valid_extension_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    id.len() <= MAX_ID_LEN && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Game ids used as file names: letters, digits, `_` and `-`, 1 to 64 characters.
pub fn check_game_id(id: &str) -> Result<(), SettingsPanelError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_GAME_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(SettingsPanelError::new(
            codes::BAD_GAME_ID,
            "a game id is 1 to 64 characters of letters, digits, '_' and '-'",
        ))
    }
}

pub(crate) fn check_extension_id(id: &str) -> Result<(), SettingsPanelError> {
    if valid_extension_id(id) {
        Ok(())
    } else {
        Err(SettingsPanelError::new(
            codes::BAD_VALUE,
            "an id is a lower-case letter followed by up to 31 letters, digits or '_'",
        ))
    }
}

fn strip_panel(path: &str) -> &str {
    let path = path.trim().trim_start_matches('.');
    if path.is_empty() || path == "panel" {
        return "";
    }
    path.strip_prefix("panel.").unwrap_or(path)
}

fn lookup(doc: &SettingsDocument, path: &str) -> Result<Value, SettingsPanelError> {
    let (head, rest) = split(path);
    match head {
        "quality" => section(&json!({ "tier": doc.quality_tier }), rest),
        "graphics" => section(&graphics_json(&doc.graphics), rest),
        "light" => match rest.strip_prefix("fog_color.") {
            Some(channel) => fog_channel(&doc.light, channel),
            None => section(&light_json(&doc.light), rest),
        },
        "water" => section(&water_json(&doc.water), rest),
        "sound" => section(&sound_json(&doc.sound), rest),
        "controls" => section(&controls_json(&doc.controls), rest),
        "sandbox" => leaf(json!(doc.sandbox), rest),
        "active_tab" => leaf(json!(doc.active_tab), rest),
        "active_mood" => leaf(json!(doc.active_mood), rest),
        "extra" => lookup_extra(doc, rest),
        _ => Err(unknown_field(path)),
    }
}

/// One channel of the fog color (`light.fog_color.0` to `.2`, the paths of the panel's rows); null
/// while the color is unset.
fn fog_channel(light: &LightFields, channel: &str) -> Result<Value, SettingsPanelError> {
    let index = match channel {
        "0" => 0,
        "1" => 1,
        "2" => 2,
        _ => return Err(unknown_field(&format!("light.fog_color.{channel}"))),
    };
    Ok(json!(light.fog_color.map(|color| color[index])))
}

fn lookup_extra(doc: &SettingsDocument, path: &str) -> Result<Value, SettingsPanelError> {
    if path.is_empty() {
        return Ok(extra_json(&doc.extra));
    }
    let (tab, rest) = split(path);
    let values = doc
        .extra
        .get(tab)
        .ok_or_else(|| SettingsPanelError::new(codes::UNKNOWN_TAB, format!("unknown extra tab `{tab}`")))?;
    if rest.is_empty() {
        return Ok(extra_tab_json(values));
    }
    let (control, tail) = split(rest);
    if !tail.is_empty() {
        return Err(unknown_field(path));
    }
    let value = values.get(control).ok_or_else(|| {
        SettingsPanelError::new(
            codes::UNKNOWN_FIELD,
            format!("unknown control `{control}` on tab `{tab}`"),
        )
    })?;
    Ok(extra_value_json(value))
}

fn section(object: &Value, rest: &str) -> Result<Value, SettingsPanelError> {
    if rest.is_empty() {
        return Ok(object.clone());
    }
    let (field, tail) = split(rest);
    if !tail.is_empty() {
        return Err(unknown_field(rest));
    }
    object.get(field).cloned().ok_or_else(|| unknown_field(rest))
}

fn leaf(value: Value, rest: &str) -> Result<Value, SettingsPanelError> {
    if rest.is_empty() {
        Ok(value)
    } else {
        Err(unknown_field(rest))
    }
}

fn split(path: &str) -> (&str, &str) {
    path.split_once('.').unwrap_or((path, ""))
}

fn unknown_field(path: &str) -> SettingsPanelError {
    SettingsPanelError::new(codes::UNKNOWN_FIELD, format!("unknown settings field `{path}`"))
}

fn graphics_json(g: &GraphicsFields) -> Value {
    json!({
        "render_scale": g.render_scale,
        "bloom": g.bloom,
        "anti_aliasing": g.anti_aliasing,
        "ssao": g.ssao,
        "auto_exposure": g.auto_exposure,
        "volumetric_fog": g.volumetric_fog,
        "gi_look": g.gi_look,
        "exposure_ev": g.exposure_ev,
        "vsync": g.vsync,
        "frame_cap": match g.frame_cap {
            FrameCap::Leave => Value::Null,
            FrameCap::Uncapped => json!("uncapped"),
            FrameCap::Capped(n) => json!(n),
        },
    })
}

fn light_json(light: &LightFields) -> Value {
    json!({
        "hour": light.hour,
        "day_of_year": light.day_of_year,
        "latitude_deg": light.latitude_deg,
        "fog_enabled": light.fog_enabled,
        "fog_density": light.fog_density,
        "fog_color": light.fog_color,
        "white_balance_kelvin": light.white_balance_kelvin,
        "tint": light.tint,
    })
}

fn water_json(water: &WaterFields) -> Value {
    json!({
        "enabled": water.enabled,
        "tier": water.tier,
        "ocean_draw": water.ocean_draw,
        "underwater": water.underwater,
        "shore": water.shore,
        "wake": water.wake,
        "dry_half_life_s": water.dry_half_life_s,
    })
}

fn sound_json(sound: &SoundFields) -> Value {
    json!({
        "master": sound.master,
        "music": sound.music,
        "sfx": sound.sfx,
        "voice": sound.voice,
        "ambience": sound.ambience,
        "mute_master": sound.mute_master,
        "mute_music": sound.mute_music,
        "mute_sfx": sound.mute_sfx,
        "mute_voice": sound.mute_voice,
        "mute_ambience": sound.mute_ambience,
    })
}

fn controls_json(controls: &ControlFields) -> Value {
    json!({
        "sensitivity": controls.sensitivity,
        "invert_y": controls.invert_y,
    })
}

fn extra_json(extra: &BTreeMap<String, BTreeMap<String, ExtraValue>>) -> Value {
    let mut object = serde_json::Map::new();
    for (tab, values) in extra {
        object.insert(tab.clone(), extra_tab_json(values));
    }
    Value::Object(object)
}

fn extra_tab_json(values: &BTreeMap<String, ExtraValue>) -> Value {
    let mut object = serde_json::Map::new();
    for (id, value) in values {
        object.insert(id.clone(), extra_value_json(value));
    }
    Value::Object(object)
}

fn extra_value_json(value: &ExtraValue) -> Value {
    match value {
        ExtraValue::Bool(v) => json!(v),
        ExtraValue::Number(v) => json!(v),
        ExtraValue::Choice(v) => json!(v),
    }
}
