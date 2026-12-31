// SPDX-License-Identifier: MPL-2.0
//! Keyboard, mouse, gamepad and touch navigation over the panel's targets.
//!
//! The four devices share one function. Mouse and touch name a target (`Point`). Keys and the
//! d-pad move the focus or edit the focused control.

use std::collections::BTreeMap;

use regia_app::prelude::*;

use super::error::{SettingsPanelError, codes};
use super::model::{ExtraControl, ExtraTab, MoodPreset, SettingsDocument};
use super::rows::{self, ControlRow, RowKind};

/// Which device produced a navigation input. Stored so a game can show the matching glyphs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InputDevice {
    /// Arrow keys, Enter and Space.
    #[default]
    Keyboard,
    /// Pointer click on a target.
    Mouse,
    /// D-pad and the south face button.
    Gamepad,
    /// A finger on a target. Targets use the comfortable touch minimum.
    Touch,
}

/// One navigation event, after the device's own control names are mapped.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsNavInput {
    /// Previous target.
    Up,
    /// Next target.
    Down,
    /// Previous tab, a lower slider, or the previous choice.
    Left,
    /// Next tab, a higher slider, or the next choice.
    Right,
    /// Press the focused target.
    Activate,
    /// Focus and press `target` (a tab, mood, control or `sandbox`).
    Point {
        /// Target id from `SettingsPanel::targets`.
        target: String,
    },
}

impl SettingsNavInput {
    /// Maps a device control name onto a panel input.
    ///
    /// Keyboard accepts `up`, `down`, `left`, `right`, `enter` and `space` (and the `arrow*`
    /// names). Gamepad accepts `dpad_up`, `dpad_down`, `dpad_left`, `dpad_right` and
    /// `button_south` (`a` and `cross` too). Mouse and touch do not use control names; the
    /// caller sends [`SettingsNavInput::Point`].
    pub fn parse(device: InputDevice, control: &str) -> Option<Self> {
        let key: String = control
            .chars()
            .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect();
        match device {
            InputDevice::Keyboard => match key.as_str() {
                "up" | "arrowup" => Some(Self::Up),
                "down" | "arrowdown" => Some(Self::Down),
                "left" | "arrowleft" => Some(Self::Left),
                "right" | "arrowright" => Some(Self::Right),
                "enter" | "return" | "space" => Some(Self::Activate),
                _ => None,
            },
            InputDevice::Gamepad => match key.as_str() {
                "dpadup" | "hatup" => Some(Self::Up),
                "dpaddown" | "hatdown" => Some(Self::Down),
                "dpadleft" | "hatleft" => Some(Self::Left),
                "dpadright" | "hatright" => Some(Self::Right),
                "buttonsouth" | "a" | "cross" => Some(Self::Activate),
                _ => None,
            },
            InputDevice::Mouse | InputDevice::Touch => None,
        }
    }
}

/// What navigation changed, besides the focused target.
#[derive(Clone, Debug, PartialEq)]
pub enum NavEffect {
    /// Focus moved and nothing else changed.
    Focus,
    /// The document changed.
    Edited,
    /// The game should open the rebind panel.
    Rebind,
}

/// Rectangle of the panel at one viewport size, in UI pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelFrame {
    /// Card origin x.
    pub card_x: f32,
    /// Card origin y.
    pub card_y: f32,
    /// Card width.
    pub card_w: f32,
    /// Card height.
    pub card_h: f32,
    /// Tab bar height.
    pub tab_h: f32,
    /// Mood column width.
    pub mood_w: f32,
    /// Body width beside the mood column.
    pub body_w: f32,
    /// Body height under the tab bar.
    pub body_h: f32,
    /// Control row height.
    pub row_h: f32,
    /// How many rows the body can show.
    pub rows_fit: u32,
}

/// Layout at `viewport_w` by `viewport_h`. A non-positive viewport yields an empty card.
pub fn frame_for(viewport_w: f32, viewport_h: f32) -> PanelFrame {
    let margin = 24.0;
    let card_w = 960.0_f32.min((viewport_w - margin * 2.0).max(0.0));
    let card_h = 720.0_f32.min((viewport_h - margin * 2.0).max(0.0));
    let tab_h = 48.0_f32.min(card_h);
    let mood_w = 200.0_f32.min(card_w * 0.28);
    let body_h = (card_h - tab_h).max(0.0);
    let row_h = 44.0;
    PanelFrame {
        card_x: (viewport_w - card_w) * 0.5,
        card_y: (viewport_h - card_h) * 0.5,
        card_w,
        card_h,
        tab_h,
        mood_w,
        body_w: (card_w - mood_w).max(0.0),
        body_h,
        row_h,
        rows_fit: if row_h > 0.0 {
            (body_h / row_h).floor() as u32
        } else {
            0
        },
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Target {
    pub id: String,
    pub role: TargetRole,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TargetRole {
    Tab(String),
    Mood(String),
    Control(ControlRow),
    Sandbox,
}

pub(crate) fn targets(
    doc: &SettingsDocument,
    tabs: &[(String, String)],
    moods: &[MoodPreset],
    extra: Option<&ExtraTab>,
    sandbox_offered: bool,
) -> Vec<Target> {
    let mut out = Vec::new();
    for (id, _) in tabs {
        out.push(Target {
            id: format!("tab:{id}"),
            role: TargetRole::Tab(id.clone()),
        });
    }
    for mood in moods {
        out.push(Target {
            id: format!("mood:{}", mood.id),
            role: TargetRole::Mood(mood.id.clone()),
        });
    }
    for row in rows::rows_for(doc, extra.map(|tab| tab.controls.as_slice())) {
        out.push(Target {
            id: row.target.clone(),
            role: TargetRole::Control(row),
        });
    }
    if sandbox_offered {
        out.push(Target {
            id: "sandbox".into(),
            role: TargetRole::Sandbox,
        });
    }
    out
}

pub(crate) fn apply_targets(
    doc: &mut SettingsDocument,
    targets: &[Target],
    focus: &mut usize,
    input: &SettingsNavInput,
    extra: &BTreeMap<String, Vec<ExtraControl>>,
) -> Result<NavEffect, SettingsPanelError> {
    if targets.is_empty() {
        return Ok(NavEffect::Focus);
    }
    *focus = (*focus).min(targets.len() - 1);
    match input {
        SettingsNavInput::Up => {
            *focus = if *focus == 0 {
                targets.len() - 1
            } else {
                *focus - 1
            };
            Ok(NavEffect::Focus)
        }
        SettingsNavInput::Down => {
            *focus = (*focus + 1) % targets.len();
            Ok(NavEffect::Focus)
        }
        SettingsNavInput::Left => nudge(doc, targets, *focus, -1, extra),
        SettingsNavInput::Right => nudge(doc, targets, *focus, 1, extra),
        SettingsNavInput::Activate => activate(doc, targets, *focus, extra),
        SettingsNavInput::Point { target } => {
            let Some(index) = targets.iter().position(|item| item.id == *target) else {
                return Err(SettingsPanelError::new(
                    codes::UNKNOWN_FIELD,
                    format!("unknown target `{target}`"),
                ));
            };
            *focus = index;
            activate(doc, targets, index, extra)
        }
    }
}

fn nudge(
    doc: &mut SettingsDocument,
    targets: &[Target],
    focus: usize,
    dir: i32,
    extra: &BTreeMap<String, Vec<ExtraControl>>,
) -> Result<NavEffect, SettingsPanelError> {
    match &targets[focus].role {
        TargetRole::Tab(_) => {
            let tabs: Vec<&str> = targets
                .iter()
                .filter_map(|target| match &target.role {
                    TargetRole::Tab(id) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            let index = tabs
                .iter()
                .position(|id| *id == doc.active_tab.as_str())
                .unwrap_or(0);
            let len = tabs.len() as i32;
            let next = (index as i32 + dir).rem_euclid(len) as usize;
            doc.active_tab = tabs[next].to_owned();
            Ok(NavEffect::Edited)
        }
        TargetRole::Control(row) => write_row(doc, row, dir, extra),
        TargetRole::Mood(_) | TargetRole::Sandbox => Ok(NavEffect::Focus),
    }
}

fn activate(
    doc: &mut SettingsDocument,
    targets: &[Target],
    focus: usize,
    extra: &BTreeMap<String, Vec<ExtraControl>>,
) -> Result<NavEffect, SettingsPanelError> {
    match &targets[focus].role {
        TargetRole::Tab(id) => {
            doc.active_tab = id.clone();
            Ok(NavEffect::Edited)
        }
        TargetRole::Mood(id) => {
            doc.active_mood = Some(id.clone());
            Ok(NavEffect::Edited)
        }
        TargetRole::Sandbox => {
            doc.sandbox = !doc.sandbox;
            Ok(NavEffect::Edited)
        }
        TargetRole::Control(row) => {
            if matches!(row.kind, RowKind::Rebind) {
                return Ok(NavEffect::Rebind);
            }
            write_row(doc, row, 0, extra)
        }
    }
}

fn write_row(
    doc: &mut SettingsDocument,
    row: &ControlRow,
    going: i32,
    extra: &BTreeMap<String, Vec<ExtraControl>>,
) -> Result<NavEffect, SettingsPanelError> {
    let Some(value) = rows::row_write(&row.kind, going) else {
        return Ok(NavEffect::Focus);
    };
    super::edit::set_path(doc, &row.path, &value, extra, &[], &[])?;
    Ok(NavEffect::Edited)
}

/// Mood id carried by a navigation effect, when the focused target was a mood.
pub(crate) fn mood_of(targets: &[Target], focus: usize) -> Option<&str> {
    match targets.get(focus).map(|target| &target.role) {
        Some(TargetRole::Mood(id)) => Some(id.as_str()),
        _ => None,
    }
}

/// A point input, used by pointer and touch bindings.
pub fn point(target: impl Into<String>) -> SettingsNavInput {
    SettingsNavInput::Point {
        target: target.into(),
    }
}

/// A navigation event from a keyboard, mouse, gamepad or touch binding.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct SettingsNavEvent {
    /// Device that produced `input`.
    pub device: InputDevice,
    /// What the panel should do.
    pub input: SettingsNavInput,
}
