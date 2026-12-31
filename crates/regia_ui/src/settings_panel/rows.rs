// SPDX-License-Identifier: MPL-2.0
//! Rows of the active tab. Navigation and the widget tree both read this list.

use serde_json::Value;

use super::model::{BUILTIN_TABS, ExtraControl, ExtraControlKind, ExtraValue, FrameCap, SettingsDocument};

/// How a row behaves under left, right and activate.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RowKind {
    /// Sets `path` to this string.
    Pick {
        /// Value written to `path`.
        value: String,
        /// This pick is the current one.
        selected: bool,
    },
    /// Boolean at `path`.
    Toggle(bool),
    /// Number at `path`.
    Slider {
        /// Current value.
        value: f32,
        /// Low end.
        min: f32,
        /// High end.
        max: f32,
        /// Step. `0` nudges by a twentieth of the span.
        step: f32,
    },
    /// String at `path`, one of `options`.
    Choice {
        /// Current option.
        current: String,
        /// Options in order.
        options: Vec<String>,
    },
    /// Asks the game to open the existing rebind panel.
    Rebind,
}

/// One control on the active tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlRow {
    /// Navigation id (`ctrl:...`).
    pub target: String,
    /// `settings` path relative to `panel`, when the row writes a field.
    pub path: String,
    /// Geist label.
    pub label: String,
    /// Monospace readout.
    pub value_label: String,
    /// Behavior.
    pub kind: RowKind,
}

/// Rows for `doc.active_tab`.
pub(crate) fn rows_for(doc: &SettingsDocument, extra: Option<&[ExtraControl]>) -> Vec<ControlRow> {
    match doc.active_tab.as_str() {
        "quality" => quality_rows(doc),
        "graphics" => graphics_rows(doc),
        "light" => light_rows(doc),
        "water" => water_rows(doc),
        "sound" => sound_rows(doc),
        "controls" => control_rows(doc),
        id => extra_rows(doc, id, extra.unwrap_or(&[])),
    }
}

fn quality_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    regia_render::QualityTier::EVERY
        .into_iter()
        .map(|tier| {
            let name = tier.name();
            let selected = doc.quality_tier.as_deref() == Some(name);
            pick("quality.tier", name, name, selected)
        })
        .collect()
}

fn graphics_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    let g = &doc.graphics;
    vec![
        slider(
            "graphics.render_scale",
            "Render scale",
            g.render_scale.unwrap_or(1.0),
            0.25,
            1.0,
            0.05,
        ),
        toggle("graphics.bloom", "Bloom", g.bloom.unwrap_or(false)),
        choice(
            "graphics.anti_aliasing",
            "Anti-aliasing",
            g.anti_aliasing.clone().unwrap_or_else(|| "none".into()),
            &["none", "fxaa", "taa", "msaa4x", "smaa"],
        ),
        choice(
            "graphics.ssao",
            "Ambient occlusion",
            g.ssao.clone().unwrap_or_else(|| "off".into()),
            &["off", "half_res", "gtao_half", "gtao_full"],
        ),
        toggle(
            "graphics.auto_exposure",
            "Auto exposure",
            g.auto_exposure.unwrap_or(false),
        ),
        toggle(
            "graphics.volumetric_fog",
            "Volumetric fog",
            g.volumetric_fog.unwrap_or(false),
        ),
        choice(
            "graphics.gi_look",
            "Lighting",
            g.gi_look.clone().unwrap_or_else(|| "profile".into()),
            &["profile", "balanced", "depth", "baked"],
        ),
        slider(
            "graphics.exposure_ev",
            "Exposure EV",
            g.exposure_ev.unwrap_or(0.0),
            -8.0,
            8.0,
            0.1,
        ),
        toggle("graphics.vsync", "Vsync", g.vsync.unwrap_or(true)),
        frame_cap_row(g.frame_cap),
    ]
}

fn frame_cap_row(cap: FrameCap) -> ControlRow {
    let current = match cap {
        FrameCap::Leave | FrameCap::Uncapped => "uncapped".to_owned(),
        FrameCap::Capped(n) => n.to_string(),
    };
    let mut options = vec!["uncapped".to_owned()];
    for n in [30, 40, 60, 120, 144, 240] {
        options.push(n.to_string());
    }
    if !options.iter().any(|option| option == &current) {
        options.push(current.clone());
    }
    choice(
        "graphics.frame_cap",
        "Frame cap",
        current,
        &options.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

fn light_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    let light = &doc.light;
    let color = light.fog_color.unwrap_or([0.7, 0.72, 0.75]);
    vec![
        slider("light.hour", "Hour", light.hour.unwrap_or(12.0), 0.0, 24.0, 0.1),
        slider(
            "light.day_of_year",
            "Day of year",
            f32::from(light.day_of_year.unwrap_or(80)),
            1.0,
            365.0,
            1.0,
        ),
        slider(
            "light.latitude_deg",
            "Latitude",
            light.latitude_deg.unwrap_or(45.0),
            -89.0,
            89.0,
            1.0,
        ),
        toggle("light.fog_enabled", "Fog", light.fog_enabled.unwrap_or(false)),
        slider(
            "light.fog_density",
            "Fog density",
            light.fog_density.unwrap_or(0.0),
            0.0,
            0.05,
            0.001,
        ),
        slider("light.fog_color.0", "Fog red", color[0], 0.0, 1.0, 0.01),
        slider("light.fog_color.1", "Fog green", color[1], 0.0, 1.0, 0.01),
        slider("light.fog_color.2", "Fog blue", color[2], 0.0, 1.0, 0.01),
        slider(
            "light.white_balance_kelvin",
            "White balance K",
            light.white_balance_kelvin.unwrap_or(6500.0),
            1667.0,
            25000.0,
            100.0,
        ),
        slider("light.tint", "Tint", light.tint.unwrap_or(0.0), -1.0, 1.0, 0.01),
    ]
}

fn water_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    let water = &doc.water;
    vec![
        toggle("water.enabled", "Water", water.enabled.unwrap_or(true)),
        choice(
            "water.tier",
            "Tier",
            water.tier.clone().unwrap_or_else(|| "auto".into()),
            &["auto", "low", "high", "ultra"],
        ),
        toggle("water.ocean_draw", "Ocean draw", water.ocean_draw.unwrap_or(true)),
        toggle(
            "water.underwater",
            "Underwater",
            water.underwater.unwrap_or(false),
        ),
        toggle("water.shore", "Shore", water.shore.unwrap_or(true)),
        toggle("water.wake", "Wake", water.wake.unwrap_or(true)),
    ]
}

fn sound_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    let sound = &doc.sound;
    vec![
        slider(
            "sound.master",
            "Master",
            sound.master.unwrap_or(1.0),
            0.0,
            1.0,
            0.05,
        ),
        toggle(
            "sound.mute_master",
            "Mute master",
            sound.mute_master.unwrap_or(false),
        ),
        slider("sound.music", "Music", sound.music.unwrap_or(1.0), 0.0, 1.0, 0.05),
        toggle(
            "sound.mute_music",
            "Mute music",
            sound.mute_music.unwrap_or(false),
        ),
        slider("sound.sfx", "Effects", sound.sfx.unwrap_or(1.0), 0.0, 1.0, 0.05),
        toggle("sound.mute_sfx", "Mute effects", sound.mute_sfx.unwrap_or(false)),
        slider("sound.voice", "Voice", sound.voice.unwrap_or(1.0), 0.0, 1.0, 0.05),
        toggle(
            "sound.mute_voice",
            "Mute voice",
            sound.mute_voice.unwrap_or(false),
        ),
        slider(
            "sound.ambience",
            "Ambience",
            sound.ambience.unwrap_or(1.0),
            0.0,
            1.0,
            0.05,
        ),
        toggle(
            "sound.mute_ambience",
            "Mute ambience",
            sound.mute_ambience.unwrap_or(false),
        ),
    ]
}

fn control_rows(doc: &SettingsDocument) -> Vec<ControlRow> {
    vec![
        slider(
            "controls.sensitivity",
            "Look sensitivity",
            doc.controls.sensitivity.unwrap_or(1.0),
            0.1,
            5.0,
            0.1,
        ),
        toggle(
            "controls.invert_y",
            "Invert look Y",
            doc.controls.invert_y.unwrap_or(false),
        ),
        ControlRow {
            target: "ctrl:controls.rebind".into(),
            path: String::new(),
            label: "Rebinding".into(),
            value_label: String::new(),
            kind: RowKind::Rebind,
        },
    ]
}

fn extra_rows(doc: &SettingsDocument, tab: &str, controls: &[ExtraControl]) -> Vec<ControlRow> {
    let stored = doc.extra.get(tab);
    controls
        .iter()
        .map(|control| {
            let path = format!("extra.{tab}.{}", control.id);
            let value = stored.and_then(|map| map.get(&control.id));
            match &control.kind {
                ExtraControlKind::Toggle => {
                    let on = match value {
                        Some(ExtraValue::Bool(v)) => *v,
                        _ => false,
                    };
                    toggle(&path, &control.label, on)
                }
                ExtraControlKind::Slider { min, max, step } => {
                    let current = match value {
                        Some(ExtraValue::Number(v)) => *v,
                        _ => *min,
                    };
                    let (min, max) = if min <= max {
                        (*min, last_step(*min, *max, *step))
                    } else {
                        (last_step(*max, *min, *step), *max)
                    };
                    slider(&path, &control.label, current, min, max, *step)
                }
                ExtraControlKind::Choice { options } => {
                    let current = match value {
                        Some(ExtraValue::Choice(v)) => v.clone(),
                        _ => options.first().cloned().unwrap_or_default(),
                    };
                    choice(
                        &path,
                        &control.label,
                        current,
                        &options.iter().map(String::as_str).collect::<Vec<_>>(),
                    )
                }
            }
        })
        .collect()
}

/// The highest value at most `hi` that is a whole number of `step`s from `lo`: the end a player can
/// reach, since a stored value is always on a step.
fn last_step(lo: f32, hi: f32, step: f32) -> f32 {
    if !(step > 0.0 && step.is_finite()) {
        return hi;
    }
    let steps = (hi - lo) / step;
    // Within the editor's tolerance of a step, `hi` is on it.
    if (steps - steps.round()).abs() <= 1.0e-3 {
        return hi;
    }
    lo + steps.floor() * step
}

/// Builtin titles plus extra tabs, in bar order.
pub(crate) fn tab_list<'a>(extra: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    let mut tabs: Vec<(String, String)> = BUILTIN_TABS
        .iter()
        .map(|(id, title)| ((*id).to_owned(), (*title).to_owned()))
        .collect();
    for (id, title) in extra {
        tabs.push((id.to_owned(), title.to_owned()));
    }
    tabs
}

fn pick(path: &str, label: &str, value: &str, selected: bool) -> ControlRow {
    ControlRow {
        target: format!("ctrl:{path}:{value}"),
        path: path.to_owned(),
        label: label.to_owned(),
        value_label: value.to_owned(),
        kind: RowKind::Pick {
            value: value.to_owned(),
            selected,
        },
    }
}

fn toggle(path: &str, label: &str, on: bool) -> ControlRow {
    ControlRow {
        target: format!("ctrl:{path}"),
        path: path.to_owned(),
        label: label.to_owned(),
        value_label: if on { "on".into() } else { "off".into() },
        kind: RowKind::Toggle(on),
    }
}

fn slider(path: &str, label: &str, value: f32, min: f32, max: f32, step: f32) -> ControlRow {
    ControlRow {
        target: format!("ctrl:{path}"),
        path: path.to_owned(),
        label: label.to_owned(),
        value_label: format_num(value),
        kind: RowKind::Slider {
            value,
            min,
            max,
            step,
        },
    }
}

fn choice(path: &str, label: &str, current: String, options: &[&str]) -> ControlRow {
    ControlRow {
        target: format!("ctrl:{path}"),
        path: path.to_owned(),
        label: label.to_owned(),
        value_label: current.clone(),
        kind: RowKind::Choice {
            current,
            options: options.iter().map(|option| (*option).to_owned()).collect(),
        },
    }
}

pub(crate) fn format_num(value: f32) -> String {
    let rounded = (value * 1000.0).round() / 1000.0;
    format!("{rounded}")
}

/// JSON value a row writes for `going` (`-1` left, `1` right, `0` activate).
pub(crate) fn row_write(kind: &RowKind, going: i32) -> Option<Value> {
    match kind {
        RowKind::Pick { value, .. } => (going == 0).then(|| Value::String(value.clone())),
        RowKind::Toggle(on) => (going == 0).then(|| Value::Bool(!on)),
        RowKind::Slider {
            value,
            min,
            max,
            step,
        } => {
            if going == 0 {
                return None;
            }
            let span = if step.is_sign_positive() && *step > 0.0 {
                *step
            } else {
                ((*max - *min) / 20.0).abs().max(0.01)
            };
            let next = (*value + span * going as f32).clamp(min.min(*max), min.max(*max));
            Some(json_number(next))
        }
        RowKind::Choice { current, options } => {
            if options.is_empty() || going == 0 && options.len() == 1 {
                return None;
            }
            let index = options.iter().position(|option| option == current).unwrap_or(0);
            let len = options.len() as i32;
            let step = if going == 0 { 1 } else { going };
            let next = (index as i32 + step).rem_euclid(len) as usize;
            Some(Value::String(options[next].clone()))
        }
        RowKind::Rebind => None,
    }
}

fn json_number(value: f32) -> Value {
    serde_json::Number::from_f64(f64::from(value))
        .map(Value::Number)
        .unwrap_or(Value::Null)
}
