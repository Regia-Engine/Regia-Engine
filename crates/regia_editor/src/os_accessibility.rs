// SPDX-License-Identifier: MPL-2.0
//! The editor follows the OS accessibility settings (`docs/specs/19-editor.md`, ADR-16831): high
//! contrast picks the high-contrast theme, the OS text size and reduced motion apply to the chrome.
//!
//! An unset preference follows the OS; a set one wins, also when it is set to its default. The
//! editor keeps the OS value in [`EditorOsAccessibility`], apart from the `OsAccessibility` of the
//! edited world, so game UI shown in the editor does not change with the developer's settings.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_platform::{OsAccessibility, OsAccessibilitySettings};
use serde_json::{Value, json};

use crate::brand_motion::REDUCED_MOTION_PREF;
use crate::editor_prefs::{
    CUSTOM_THEME_PREF, EditorPreferences, PrefKind, PrefValue, TEXT_SCALE_PREF, THEME_PREF, find_pref,
};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// The theme worn while the OS asks for high contrast and no theme is chosen.
pub const HIGH_CONTRAST_THEME: &str = "high-contrast";

/// The preferences that follow the OS while they are unset.
pub const OS_FOLLOWING_PREFS: [&str; 3] = [THEME_PREF, TEXT_SCALE_PREF, REDUCED_MOTION_PREF];

/// The OS accessibility settings as the editor chrome sees them. The window loop reports into it;
/// `editor.os_accessibility` simulates.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct EditorOsAccessibility(pub OsAccessibility);

/// Stores what the OS reports for the chrome. A report made before a frame applies in that frame.
/// Returns whether the settings in force changed.
pub fn report(world: &mut World, settings: OsAccessibilitySettings) -> bool {
    world
        .get_resource_or_insert_with(EditorOsAccessibility::default)
        .0
        .report(settings)
}

/// The OS settings in force for the chrome (nothing reported in a headless editor).
#[must_use]
pub fn current(world: &World) -> OsAccessibilitySettings {
    world
        .get_resource::<EditorOsAccessibility>()
        .map(|os| os.0.current())
        .unwrap_or_default()
}

/// Whether `key` follows the OS while it is unset.
#[must_use]
pub fn follows_os(key: &str) -> bool {
    OS_FOLLOWING_PREFS.contains(&key)
}

/// Where the effective value of a preference comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefSource {
    /// The user set it.
    User,
    /// It is unset and the OS has a say.
    Os,
    /// It is unset and the OS says nothing.
    Default,
}

impl PrefSource {
    /// The wire name: `user`, `os` or `default`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Os => "os",
            Self::Default => "default",
        }
    }
}

/// The reduced motion in force: the preference when set, else the OS value.
#[must_use]
pub fn reduced_motion(prefs: &EditorPreferences, os: &OsAccessibilitySettings) -> bool {
    if prefs.is_default(REDUCED_MOTION_PREF) {
        os.wants_reduced_motion()
    } else {
        prefs.bool(REDUCED_MOTION_PREF)
    }
}

/// The text scale in force: the preference when set, else the OS value held to the preference's
/// range.
#[must_use]
pub fn text_scale(prefs: &EditorPreferences, os: &OsAccessibilitySettings) -> f64 {
    match os.text_scale {
        Some(scale) if prefs.is_default(TEXT_SCALE_PREF) => {
            let (min, max) = match find_pref(TEXT_SCALE_PREF).map(|def| def.kind) {
                Some(PrefKind::Float { min, max }) => (min, max),
                _ => (1.0, 1.0),
            };
            // Hundredths: an OS 1.2 is shown and reported as 1.2, not as its f32 widened.
            ((f64::from(scale) * 100.0).round() / 100.0).clamp(min, max)
        }
        _ => prefs.float(TEXT_SCALE_PREF),
    }
}

/// The theme choice in force: the preference when it or a saved theme is set, else the
/// high-contrast theme while the OS asks for it.
#[must_use]
pub fn theme_choice<'a>(prefs: &'a EditorPreferences, os: &OsAccessibilitySettings) -> &'a str {
    if os.wants_high_contrast() && theme_is_unset(prefs) {
        HIGH_CONTRAST_THEME
    } else {
        prefs.text_ref(THEME_PREF)
    }
}

fn theme_is_unset(prefs: &EditorPreferences) -> bool {
    prefs.is_default(THEME_PREF) && prefs.text_ref(CUSTOM_THEME_PREF).is_empty()
}

/// The value of `key` in force: [`EditorPreferences::get`], with the OS value in place of an unset
/// preference that follows it. `None` for an unknown key.
#[must_use]
pub fn effective(prefs: &EditorPreferences, os: &OsAccessibilitySettings, key: &str) -> Option<PrefValue> {
    match key {
        THEME_PREF => Some(PrefValue::Text(theme_choice(prefs, os).to_owned())),
        TEXT_SCALE_PREF => Some(PrefValue::Float(text_scale(prefs, os))),
        REDUCED_MOTION_PREF => Some(PrefValue::Bool(reduced_motion(prefs, os))),
        _ => prefs.get(key),
    }
}

/// Where [`effective`] takes the value of `key` from.
#[must_use]
pub fn source(prefs: &EditorPreferences, os: &OsAccessibilitySettings, key: &str) -> PrefSource {
    let (unset, os_says) = match key {
        THEME_PREF => (theme_is_unset(prefs), os.high_contrast.is_some()),
        TEXT_SCALE_PREF => (prefs.is_default(key), os.text_scale.is_some()),
        REDUCED_MOTION_PREF => (prefs.is_default(key), os.reduced_motion.is_some()),
        _ => (prefs.is_default(key), false),
    };
    match (unset, os_says) {
        (false, _) => PrefSource::User,
        (true, true) => PrefSource::Os,
        (true, false) => PrefSource::Default,
    }
}

fn reply(world: &World) -> Value {
    let os = world
        .get_resource::<EditorOsAccessibility>()
        .copied()
        .unwrap_or_default()
        .0;
    let unset = EditorPreferences::default();
    let prefs = world.get_resource::<EditorPreferences>().unwrap_or(&unset);
    let current = os.current();
    let rows: serde_json::Map<String, Value> = OS_FOLLOWING_PREFS
        .iter()
        .map(|key| {
            let own = (!prefs.is_default(key)).then(|| prefs.get(key).map(|v| v.to_json()));
            (
                (*key).to_owned(),
                json!({
                    "override": own.flatten(),
                    "effective": effective(prefs, &current, key).map(|v| v.to_json()),
                    "source": source(prefs, &current, key).name(),
                }),
            )
        })
        .collect();
    json!({
        "os": regia_agent::os_accessibility::settings_json(&current),
        "reported": regia_agent::os_accessibility::settings_json(&os.reported()),
        "simulated": os.simulated().is_some(),
        "prefs": rows,
    })
}

/// `editor.os_accessibility { simulate?, clear? }`.
fn os_accessibility(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(next) = regia_agent::os_accessibility::simulate_param(params)? {
        world
            .get_resource_or_insert_with(EditorOsAccessibility::default)
            .0
            .simulate(next);
    }
    Ok(reply(world))
}

/// The agent method, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    const PARAMS: [ParamSchema; 2] = regia_agent::os_accessibility::PARAMS;
    vec![(
        MethodSchema {
            name: "editor.os_accessibility",
            tool: "os_accessibility",
            description: "The OS accessibility settings the editor chrome follows (high contrast, text size, reduced motion) and, for the theme, text scale and reduced motion preferences, the user's override, the value in force and where it comes from. With no parameters it only reports. simulate stands in for an OS change until clear, and applies on the editor's next frame. An override is editor.prefs_set; editor.prefs_reset returns to the OS value.",
            params: &PARAMS,
            result: "{ os: { high_contrast, text_scale, reduced_motion }, reported, simulated, prefs: { <key>: { override, effective, source: user | os | default } } }",
            mutating: true,
            permission: Permission::EditScene,
        },
        os_accessibility,
    )]
}

#[cfg(test)]
mod tests;
