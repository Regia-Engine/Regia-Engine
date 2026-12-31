// SPDX-License-Identifier: MPL-2.0
//! `settings.list_tabs`, `settings.apply_preset`, and the `panel` path of `settings.get` and
//! `settings.set` (ADR-16502).
//!
//! Render fields are applied by `regia_ui`. This module copies audio, input, display and water
//! onto the resources that already own them, when those resources are in the world.

use regia_app::prelude::*;
use regia_framework::settings::{AudioBusSettings, GameSettings, GraphicsPreset};
use regia_render::QualityTier;
use regia_terrain::{WaterSettings, WaterTier};
use regia_ui::{
    ControlFields, FrameCap, SettingsDocument, SettingsHostBridge, SettingsPanel, SoundFields, WaterFields,
    frame_cap_value, publish_settings,
};
use serde_json::{Value, json};

use crate::params::opt_str;
use crate::protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND, RpcError};

/// True when `path` is the settings panel (`panel` or `panel.*`), not a `GameSettings` field.
pub fn is_panel_path(path: &str) -> bool {
    let path = path.trim().trim_start_matches('.');
    path == "panel" || path.starts_with("panel.")
}

/// `settings.list_tabs`. Inserts a default panel when the world has none, so `{}` succeeds.
pub fn list_tabs(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    if world.get_resource::<SettingsPanel>().is_none() {
        world.insert_resource(SettingsPanel::default());
    }
    Ok(world.resource::<SettingsPanel>().list_json())
}

/// `settings.apply_preset`. Does not insert a panel.
pub fn apply_preset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if world.get_resource::<SettingsPanel>().is_none() {
        return Err(no_panel());
    }
    let kind = opt_str(params, "kind")?.ok_or_else(|| bad_params("kind is \"quality\" or \"mood\""))?;
    let id = opt_str(params, "id")?.ok_or_else(|| bad_params("id is a quality tier or a mood id"))?;
    let panel = {
        let mut panel = world.resource_mut::<SettingsPanel>();
        panel.apply_preset(kind, id).map_err(from_panel)?
    };
    publish_settings(world);
    Ok(json!({
        "kind": kind,
        "id": id,
        "applied": true,
        "panel": panel,
    }))
}

/// `settings.get` for a `panel` path.
pub fn panel_get(world: &World, path: &str) -> Result<Value, RpcError> {
    let Some(panel) = world.get_resource::<SettingsPanel>() else {
        return Err(no_panel());
    };
    let value = panel.get_path(path).map_err(from_panel)?;
    Ok(json!({ "path": path, "value": value }))
}

/// `settings.set` for a `panel` path. `dry_run` returns before and after and writes nothing.
pub fn panel_set(world: &mut World, path: &str, value: &Value, dry_run: bool) -> Result<Value, RpcError> {
    let Some(panel) = world.get_resource::<SettingsPanel>() else {
        return Err(no_panel());
    };
    let before = panel.get_path(path).map_err(from_panel)?;
    if dry_run {
        let mut scratch = panel.clone();
        let after = scratch.set_path(path, value).map_err(from_panel)?;
        return Ok(json!({ "path": path, "before": before, "after": after }));
    }
    let after = {
        let mut panel = world.resource_mut::<SettingsPanel>();
        panel.set_path(path, value).map_err(from_panel)?
    };
    publish_settings(world);
    Ok(json!({ "path": path, "before": before, "after": after }))
}

/// Copies panel audio, input, display and water onto the live resources.
///
/// Render fields are already on `RenderSettings` when this runs. Missing resources are skipped.
pub fn install_host(app: &mut App) {
    app.insert_resource(SettingsHostBridge {
        apply: apply_hosted,
        pull: pull_hosted,
    });
}

fn apply_hosted(world: &mut World, doc: &SettingsDocument) {
    if let Some(mut settings) = world.get_resource_mut::<GameSettings>() {
        if let Some(name) = doc.quality_tier.as_deref()
            && let Some(tier) = QualityTier::from_name(name)
        {
            settings.graphics.choose_preset(GraphicsPreset::from_tier(tier));
        }
        if let Some(scale) = doc.graphics.render_scale {
            settings.graphics.render_scale = Some(scale);
        }
        if let Some(vsync) = doc.graphics.vsync {
            settings.display.vsync = vsync;
        }
        if let Some(cap) = frame_cap_value(doc.graphics.frame_cap) {
            settings.display.frame_cap = cap;
        }
        copy_sound(&mut settings.audio, &doc.sound);
        if let Some(sensitivity) = doc.controls.sensitivity {
            settings.input.sensitivity = sensitivity;
        }
        if let Some(invert_y) = doc.controls.invert_y {
            settings.input.invert_y = invert_y;
        }
    }
    if let Some(mut water) = world.get_resource_mut::<WaterSettings>() {
        if let Some(enabled) = doc.water.enabled {
            water.enabled = enabled;
        }
        if let Some(tier) = doc.water.tier.as_deref() {
            water.tier = match tier {
                "auto" => None,
                "low" => Some(WaterTier::Low),
                "high" => Some(WaterTier::High),
                "ultra" => Some(WaterTier::Ultra),
                _ => water.tier,
            };
        }
        if let Some(ocean_draw) = doc.water.ocean_draw {
            water.ocean_draw = ocean_draw;
        }
        if let Some(underwater) = doc.water.underwater {
            water.underwater = underwater;
        }
        if let Some(shore) = doc.water.shore {
            water.shore = shore;
        }
        if let Some(wake) = doc.water.wake {
            water.wake = wake;
        }
        // The file is user data: a negative or non-finite value keeps the running setting.
        if let Some(seconds) = doc.water.dry_half_life_s
            && seconds.is_finite()
            && seconds >= 0.0
        {
            water.dry_half_life_s = seconds;
        }
    }
    push_audio_buses(world, &doc.sound);
}

fn pull_hosted(world: &mut World) {
    let (sound, controls, vsync, frame_cap, water) = host_patch(world);
    if let Some(mut panel) = world.get_resource_mut::<SettingsPanel>() {
        panel.pull_host_unset(&sound, &controls, vsync, frame_cap, &water);
    }
}

fn host_patch(world: &World) -> (SoundFields, ControlFields, Option<bool>, FrameCap, WaterFields) {
    let settings = world.get_resource::<GameSettings>();
    let sound = settings.map(|settings| SoundFields {
        master: Some(settings.audio.master),
        music: Some(settings.audio.music),
        sfx: Some(settings.audio.sfx),
        voice: Some(settings.audio.voice),
        ambience: Some(settings.audio.ambience),
        mute_master: Some(settings.audio.mute_master),
        mute_music: Some(settings.audio.mute_music),
        mute_sfx: Some(settings.audio.mute_sfx),
        mute_voice: Some(settings.audio.mute_voice),
        mute_ambience: Some(settings.audio.mute_ambience),
    });
    let controls = settings.map(|settings| ControlFields {
        sensitivity: Some(settings.input.sensitivity),
        invert_y: Some(settings.input.invert_y),
    });
    let vsync = settings.map(|settings| settings.display.vsync);
    let frame_cap = settings.map(|settings| match settings.display.frame_cap {
        Some(fps) => FrameCap::Capped(fps),
        None => FrameCap::Uncapped,
    });
    let water = world.get_resource::<WaterSettings>().map(|water| WaterFields {
        enabled: Some(water.enabled),
        tier: Some(match water.tier {
            None => "auto".to_owned(),
            Some(WaterTier::Low) => "low".to_owned(),
            Some(WaterTier::High) => "high".to_owned(),
            Some(WaterTier::Ultra) => "ultra".to_owned(),
        }),
        ocean_draw: Some(water.ocean_draw),
        underwater: Some(water.underwater),
        shore: Some(water.shore),
        wake: Some(water.wake),
        dry_half_life_s: Some(water.dry_half_life_s),
    });
    (
        sound.unwrap_or_default(),
        controls.unwrap_or_default(),
        vsync,
        frame_cap.unwrap_or(FrameCap::Leave),
        water.unwrap_or_default(),
    )
}

fn copy_sound(audio: &mut AudioBusSettings, sound: &SoundFields) {
    if let Some(master) = sound.master {
        audio.master = master;
    }
    if let Some(music) = sound.music {
        audio.music = music;
    }
    if let Some(sfx) = sound.sfx {
        audio.sfx = sfx;
    }
    if let Some(voice) = sound.voice {
        audio.voice = voice;
    }
    if let Some(ambience) = sound.ambience {
        audio.ambience = ambience;
    }
    if let Some(mute) = sound.mute_master {
        audio.mute_master = mute;
    }
    if let Some(mute) = sound.mute_music {
        audio.mute_music = mute;
    }
    if let Some(mute) = sound.mute_sfx {
        audio.mute_sfx = mute;
    }
    if let Some(mute) = sound.mute_voice {
        audio.mute_voice = mute;
    }
    if let Some(mute) = sound.mute_ambience {
        audio.mute_ambience = mute;
    }
}

/// The same linear-to-dB map the settings plugin uses (`20·log10`, floor -80).
fn linear_to_db(volume: f32) -> f32 {
    if volume.is_finite() && volume > 0.0 {
        (20.0 * volume.log10()).max(-80.0)
    } else {
        -80.0
    }
}

fn push_audio_buses(world: &mut World, sound: &SoundFields) {
    let Some(mut audio) = world.get_resource_mut::<regia_audio::Audio>() else {
        return;
    };
    for (bus, volume, mute) in [
        ("Master", sound.master, sound.mute_master),
        ("Music", sound.music, sound.mute_music),
        ("Sfx", sound.sfx, sound.mute_sfx),
        ("Voice", sound.voice, sound.mute_voice),
        ("Ambience", sound.ambience, sound.mute_ambience),
    ] {
        if let Some(volume) = volume {
            let _ = audio.set_bus_volume(bus, linear_to_db(volume), std::time::Duration::ZERO);
        }
        if let Some(mute) = mute {
            let _ = audio.set_bus_mute(bus, mute);
        }
    }
}

fn no_panel() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        regia_ui::settings_panel::codes::NO_PANEL,
        "no settings panel in this app",
        "call settings.list_tabs, or add SettingsPanelPlugin",
    )
}

fn bad_params(message: &str) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        regia_ui::settings_panel::codes::BAD_PARAMS,
        message,
        "pass kind and id",
    )
}

fn from_panel(err: regia_ui::SettingsPanelError) -> RpcError {
    let jsonrpc = match err.code {
        regia_ui::settings_panel::codes::NO_PANEL
        | regia_ui::settings_panel::codes::UNKNOWN_TAB
        | regia_ui::settings_panel::codes::UNKNOWN_FIELD
        | regia_ui::settings_panel::codes::UNKNOWN_PRESET => NOT_FOUND,
        regia_ui::settings_panel::codes::IO => INTERNAL_ERROR,
        _ => INVALID_PARAMS,
    };
    RpcError::new(
        jsonrpc,
        err.code,
        err.message,
        "see settings.list_tabs for tabs and moods",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_tabs_accepts_an_empty_object() {
        let method = "settings.list_tabs";
        let mut world = World::new();
        let listed = list_tabs(&mut world, &json!({})).expect(method);
        assert!(listed["tabs"].as_array().expect("tabs").len() >= 6);
        assert!(world.get_resource::<SettingsPanel>().is_some());
    }

    #[test]
    fn apply_preset_rejects_a_missing_panel_and_missing_params() {
        let method = "settings.apply_preset";
        let mut world = World::new();
        let missing = apply_preset(&mut world, &json!({})).expect_err(method);
        assert_eq!(
            missing.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("settings_no_panel")
        );
        list_tabs(&mut world, &json!({})).expect("list tabs");
        let params = apply_preset(&mut world, &json!({})).expect_err("params");
        assert_eq!(
            params.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("settings_bad_params")
        );
    }

    #[test]
    fn apply_preset_writes_the_clock_and_get_set_round_trip() {
        let mut world = World::new();
        world.insert_resource(SettingsPanel::default());
        world.insert_resource(GameSettings::default());
        world.insert_resource(WaterSettings::default());
        install_on(&mut world);
        let applied = apply_preset(&mut world, &json!({ "kind": "mood", "id": "clear_noon" })).expect("mood");
        assert_eq!(applied["applied"], json!(true));
        assert!((world.resource::<regia_render::TimeOfDay>().hour - 12.0).abs() < 1.0e-3);
        let got = panel_get(&world, "panel.light.hour").expect("hour");
        assert_eq!(got["value"], json!(12.0));
        let set = panel_set(&mut world, "panel.sound.master", &json!(0.25), false).expect("master");
        assert_eq!(set["after"], json!(0.25));
        assert_eq!(world.resource::<GameSettings>().audio.master, 0.25);
        let before = world.resource::<GameSettings>().audio.master;
        // 0.5 is exact in f32. A value such as 0.1 round-trips to a different JSON number.
        let dry = panel_set(&mut world, "panel.sound.master", &json!(0.5), true).expect("dry run");
        assert_eq!(dry["before"], json!(0.25));
        assert_eq!(dry["after"], json!(0.5));
        assert_eq!(world.resource::<GameSettings>().audio.master, before);
        panel_set(&mut world, "panel.water.tier", &json!("ultra"), false).expect("water");
        assert_eq!(world.resource::<WaterSettings>().tier, Some(WaterTier::Ultra));
        panel_set(&mut world, "panel.water.dry_half_life_s", &json!(2.0), false).expect("dry-off");
        assert_eq!(world.resource::<WaterSettings>().dry_half_life_s, 2.0);
        let dry_off = panel_get(&world, "panel.water.dry_half_life_s").expect("dry-off");
        assert_eq!(dry_off["value"], json!(2.0));
        panel_set(&mut world, "panel.graphics.render_scale", &json!(0.5), false).expect("scale");
        assert_eq!(
            world
                .resource::<regia_render::RenderSettings>()
                .profile
                .render_scale,
            0.5
        );
        assert_eq!(world.resource::<GameSettings>().graphics.render_scale, Some(0.5));
        let missing = panel_get(&World::new(), "panel");
        assert!(missing.is_err());
    }

    fn install_on(world: &mut World) {
        world.insert_resource(SettingsHostBridge {
            apply: apply_hosted,
            pull: pull_hosted,
        });
    }
}
