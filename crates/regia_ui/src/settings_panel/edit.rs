// SPDX-License-Identifier: MPL-2.0
//! Writes one `panel.*` path. Rejects a value the engine would not store.

use std::collections::BTreeMap;

use serde_json::Value;

use super::bind::{gi_known, parse_aa, parse_ssao, wrap_hour};
use super::error::{SettingsPanelError, codes};
use super::model::{
    ExtraControl, ExtraControlKind, ExtraValue, FrameCap, SettingsDocument, check_extension_id,
    is_builtin_tab,
};

/// Sets `path` (`panel.light.hour`, or `light.hour`) to `value`.
pub fn set_path(
    doc: &mut SettingsDocument,
    path: &str,
    value: &Value,
    extra_tabs: &BTreeMap<String, Vec<ExtraControl>>,
    known_tabs: &[String],
    known_moods: &[String],
) -> Result<(), SettingsPanelError> {
    let path = path.trim().trim_start_matches('.');
    let path = path.strip_prefix("panel.").unwrap_or(path);
    if path.is_empty() || path == "panel" {
        return Err(SettingsPanelError::new(
            codes::BAD_VALUE,
            "set one field, such as panel.light.hour",
        ));
    }
    let (head, rest) = split(path);
    match head {
        "quality" => set_quality(doc, rest, value),
        "graphics" => set_graphics(doc, rest, value),
        "light" => set_light(doc, rest, value),
        "water" => set_water(doc, rest, value),
        "sound" => set_sound(doc, rest, value),
        "controls" => set_controls(doc, rest, value),
        "sandbox" => {
            no_tail(rest)?;
            doc.sandbox = expect_bool(value)?;
            Ok(())
        }
        "active_tab" => {
            no_tail(rest)?;
            let tab = expect_string(value)?;
            if !known_tabs.iter().any(|id| id == &tab) {
                return Err(SettingsPanelError::new(
                    codes::UNKNOWN_TAB,
                    format!("unknown tab `{tab}`"),
                ));
            }
            doc.active_tab = tab;
            Ok(())
        }
        "active_mood" => set_mood(doc, rest, value, known_moods),
        "extra" => set_extra(doc, rest, value, extra_tabs),
        _ => Err(unknown(path)),
    }
}

fn set_quality(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    no_tail(tail)?;
    if field != "tier" {
        return Err(unknown(path));
    }
    let name = expect_string(value)?;
    let Some(tier) = regia_render::QualityTier::from_name(&name) else {
        return Err(SettingsPanelError::new(
            codes::UNKNOWN_PRESET,
            format!("unknown quality tier `{name}`"),
        ));
    };
    doc.quality_tier = Some(tier.name().to_owned());
    doc.graphics.clear_preset_columns();
    Ok(())
}

fn set_graphics(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    no_tail(tail)?;
    let g = &mut doc.graphics;
    match field {
        "render_scale" => {
            let n = expect_finite(value)?;
            if !(0.25..=1.0).contains(&n) {
                return Err(bad("render_scale is 0.25 to 1"));
            }
            g.render_scale = Some(n);
        }
        "bloom" => g.bloom = Some(expect_bool(value)?),
        "anti_aliasing" => {
            let name = expect_string(value)?;
            if parse_aa(&name).is_none() {
                return Err(bad("anti_aliasing is none, fxaa, taa, msaa4x or smaa"));
            }
            g.anti_aliasing = Some(name);
        }
        "ssao" => {
            let name = expect_string(value)?;
            if parse_ssao(&name).is_none() {
                return Err(bad("ssao is off, half_res, gtao_half or gtao_full"));
            }
            g.ssao = Some(name);
        }
        "auto_exposure" => g.auto_exposure = Some(expect_bool(value)?),
        "volumetric_fog" => g.volumetric_fog = Some(expect_bool(value)?),
        "gi_look" => {
            let name = expect_string(value)?;
            if !gi_known(&name) {
                return Err(bad("gi_look is balanced, depth, baked or profile"));
            }
            g.gi_look = Some(name);
        }
        "exposure_ev" => g.exposure_ev = Some(expect_finite(value)?),
        "vsync" => g.vsync = Some(expect_bool(value)?),
        "frame_cap" => g.frame_cap = expect_frame_cap(value)?,
        _ => return Err(unknown(path)),
    }
    Ok(())
}

fn set_light(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    if field == "fog_color" && !tail.is_empty() {
        return set_fog_channel(doc, tail, value);
    }
    no_tail(tail)?;
    let light = &mut doc.light;
    match field {
        "hour" => {
            let hour = expect_finite(value)?;
            light.hour = Some(wrap_hour(hour));
        }
        "day_of_year" => {
            let day = expect_u32(value, 1, 365)?;
            light.day_of_year = Some(day as u16);
        }
        "latitude_deg" => {
            let lat = expect_finite(value)?;
            if !(-89.0..=89.0).contains(&lat) {
                return Err(bad("latitude_deg is -89 to 89"));
            }
            light.latitude_deg = Some(lat);
        }
        "fog_enabled" => light.fog_enabled = Some(expect_bool(value)?),
        "fog_density" => {
            let density = expect_finite(value)?;
            if density < 0.0 {
                return Err(bad("fog_density is zero or positive"));
            }
            light.fog_density = Some(density);
        }
        "fog_color" => light.fog_color = Some(expect_rgb(value)?),
        "white_balance_kelvin" => {
            let kelvin = expect_finite(value)?;
            if !(1667.0..=25000.0).contains(&kelvin) {
                return Err(bad("white_balance_kelvin is 1667 to 25000"));
            }
            light.white_balance_kelvin = Some(kelvin);
        }
        "tint" => {
            let tint = expect_finite(value)?;
            if !(-1.0..=1.0).contains(&tint) {
                return Err(bad("tint is -1 to 1"));
            }
            light.tint = Some(tint);
        }
        _ => return Err(unknown(path)),
    }
    Ok(())
}

fn set_fog_channel(doc: &mut SettingsDocument, tail: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (index, more) = split(tail);
    no_tail(more)?;
    let channel = match index {
        "0" => 0,
        "1" => 1,
        "2" => 2,
        _ => return Err(unknown(tail)),
    };
    let sample = expect_finite(value)?;
    let mut color = doc.light.fog_color.unwrap_or([0.7, 0.72, 0.75]);
    color[channel] = sample;
    doc.light.fog_color = Some(color);
    Ok(())
}

fn set_water(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    no_tail(tail)?;
    let water = &mut doc.water;
    match field {
        "enabled" => water.enabled = Some(expect_bool(value)?),
        "tier" => {
            let name = expect_string(value)?;
            if !matches!(name.as_str(), "auto" | "low" | "high" | "ultra") {
                return Err(bad("water tier is auto, low, high or ultra"));
            }
            water.tier = Some(name);
        }
        "ocean_draw" => water.ocean_draw = Some(expect_bool(value)?),
        "underwater" => water.underwater = Some(expect_bool(value)?),
        "shore" => water.shore = Some(expect_bool(value)?),
        "wake" => water.wake = Some(expect_bool(value)?),
        "dry_half_life_s" => {
            let seconds = expect_finite(value)?;
            if seconds < 0.0 {
                return Err(bad("expected 0 or more seconds"));
            }
            water.dry_half_life_s = Some(seconds);
        }
        _ => return Err(unknown(path)),
    }
    Ok(())
}

fn set_sound(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    no_tail(tail)?;
    let sound = &mut doc.sound;
    match field {
        "master" => sound.master = Some(expect_unit(value)?),
        "music" => sound.music = Some(expect_unit(value)?),
        "sfx" => sound.sfx = Some(expect_unit(value)?),
        "voice" => sound.voice = Some(expect_unit(value)?),
        "ambience" => sound.ambience = Some(expect_unit(value)?),
        "mute_master" => sound.mute_master = Some(expect_bool(value)?),
        "mute_music" => sound.mute_music = Some(expect_bool(value)?),
        "mute_sfx" => sound.mute_sfx = Some(expect_bool(value)?),
        "mute_voice" => sound.mute_voice = Some(expect_bool(value)?),
        "mute_ambience" => sound.mute_ambience = Some(expect_bool(value)?),
        _ => return Err(unknown(path)),
    }
    Ok(())
}

fn set_controls(doc: &mut SettingsDocument, path: &str, value: &Value) -> Result<(), SettingsPanelError> {
    let (field, tail) = split(path);
    no_tail(tail)?;
    match field {
        "sensitivity" => doc.controls.sensitivity = Some(expect_finite(value)?),
        "invert_y" => doc.controls.invert_y = Some(expect_bool(value)?),
        _ => return Err(unknown(path)),
    }
    Ok(())
}

fn set_mood(
    doc: &mut SettingsDocument,
    path: &str,
    value: &Value,
    known_moods: &[String],
) -> Result<(), SettingsPanelError> {
    no_tail(path)?;
    if value.is_null() {
        doc.active_mood = None;
        return Ok(());
    }
    let id = expect_string(value)?;
    if !known_moods.iter().any(|mood| mood == &id) {
        return Err(SettingsPanelError::new(
            codes::UNKNOWN_PRESET,
            format!("unknown mood `{id}`"),
        ));
    }
    doc.active_mood = Some(id);
    Ok(())
}

fn set_extra(
    doc: &mut SettingsDocument,
    path: &str,
    value: &Value,
    extra_tabs: &BTreeMap<String, Vec<ExtraControl>>,
) -> Result<(), SettingsPanelError> {
    let (tab, rest) = split(path);
    if rest.is_empty() {
        return Err(bad("set panel.extra.<tab>.<control>"));
    }
    check_extension_id(tab)?;
    if is_builtin_tab(tab) {
        return Err(SettingsPanelError::new(
            codes::UNKNOWN_TAB,
            format!("`{tab}` is a builtin tab, not an extra tab"),
        ));
    }
    let controls = extra_tabs
        .get(tab)
        .ok_or_else(|| SettingsPanelError::new(codes::UNKNOWN_TAB, format!("unknown extra tab `{tab}`")))?;
    let (control_id, tail) = split(rest);
    no_tail(tail)?;
    let control = controls.iter().find(|c| c.id == control_id).ok_or_else(|| {
        SettingsPanelError::new(
            codes::UNKNOWN_FIELD,
            format!("unknown control `{control_id}` on tab `{tab}`"),
        )
    })?;
    let stored = match &control.kind {
        ExtraControlKind::Toggle => ExtraValue::Bool(expect_bool(value)?),
        ExtraControlKind::Slider { min, max, step } => {
            ExtraValue::Number(expect_slider(value, *min, *max, *step)?)
        }
        ExtraControlKind::Choice { options } => {
            let choice = expect_string(value)?;
            if !options.iter().any(|option| option == &choice) {
                return Err(bad(format!("`{choice}` is not an option of `{control_id}`")));
            }
            ExtraValue::Choice(choice)
        }
    };
    doc.extra
        .entry(tab.to_owned())
        .or_default()
        .insert(control_id.to_owned(), stored);
    Ok(())
}

fn expect_frame_cap(value: &Value) -> Result<FrameCap, SettingsPanelError> {
    if value.is_null() {
        return Ok(FrameCap::Uncapped);
    }
    if let Some(text) = value.as_str() {
        if text == "uncapped" {
            return Ok(FrameCap::Uncapped);
        }
        let n: u32 = text
            .parse()
            .map_err(|_| bad("frame_cap is uncapped or a whole number of 1 or more"))?;
        if n == 0 {
            return Err(bad("frame_cap rejects 0; use uncapped"));
        }
        return Ok(FrameCap::Capped(n));
    }
    let n = expect_u32(value, 1, u32::MAX)?;
    Ok(FrameCap::Capped(n))
}

fn expect_slider(value: &Value, min: f32, max: f32, step: f32) -> Result<f32, SettingsPanelError> {
    let n = expect_finite(value)?;
    let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
    if !(lo..=hi).contains(&n) {
        return Err(bad(format!("value is {lo} to {hi}")));
    }
    if step > 0.0 && step.is_finite() {
        let steps = ((n - lo) / step).round();
        let snapped = lo + steps * step;
        if (snapped - n).abs() > step * 1.0e-3 && (snapped - n).abs() > 1.0e-4 {
            return Err(bad(format!("value is a multiple of {step} from {lo}")));
        }
        return Ok(snapped.clamp(lo, hi));
    }
    Ok(n)
}

fn expect_unit(value: &Value) -> Result<f32, SettingsPanelError> {
    let n = expect_finite(value)?;
    if !(0.0..=1.0).contains(&n) {
        return Err(bad("a volume is 0 to 1"));
    }
    Ok(n)
}

fn expect_rgb(value: &Value) -> Result<[f32; 3], SettingsPanelError> {
    let Some(items) = value.as_array() else {
        return Err(bad("fog_color is [r, g, b]"));
    };
    if items.len() != 3 {
        return Err(bad("fog_color is three numbers"));
    }
    let mut color = [0.0; 3];
    for (i, item) in items.iter().enumerate() {
        color[i] = expect_finite(item)?;
    }
    Ok(color)
}

fn expect_bool(value: &Value) -> Result<bool, SettingsPanelError> {
    value.as_bool().ok_or_else(|| bad("expected a boolean"))
}

fn expect_string(value: &Value) -> Result<String, SettingsPanelError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| bad("expected a string"))
}

fn expect_finite(value: &Value) -> Result<f32, SettingsPanelError> {
    let n = value.as_f64().ok_or_else(|| bad("expected a number"))? as f32;
    if n.is_finite() {
        Ok(n)
    } else {
        Err(bad("expected a finite number"))
    }
}

fn expect_u32(value: &Value, min: u32, max: u32) -> Result<u32, SettingsPanelError> {
    let n = value.as_f64().ok_or_else(|| bad("expected a number"))?;
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
        return Err(bad("expected a whole number"));
    }
    let n = n as u64;
    if n < u64::from(min) || n > u64::from(max) {
        return Err(bad(format!("expected a whole number from {min} to {max}")));
    }
    Ok(n as u32)
}

fn no_tail(tail: &str) -> Result<(), SettingsPanelError> {
    if tail.is_empty() {
        Ok(())
    } else {
        Err(unknown(tail))
    }
}

fn split(path: &str) -> (&str, &str) {
    path.split_once('.').unwrap_or((path, ""))
}

fn unknown(path: &str) -> SettingsPanelError {
    SettingsPanelError::new(codes::UNKNOWN_FIELD, format!("unknown settings field `{path}`"))
}

fn bad(message: impl Into<String>) -> SettingsPanelError {
    SettingsPanelError::new(codes::BAD_VALUE, message)
}
