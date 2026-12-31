// SPDX-License-Identifier: MPL-2.0
//! In-game settings panel (ADR-16502).
//!
//! Six builtin tabs edit the engine's existing quality, graphics, light, water, sound and
//! control fields. A game adds tabs and a sandbox toggle, and names extra moods. Each game
//! keeps its own file. The widget tree is opt-in through [`SettingsPanelPlugin`].

mod bind;
mod edit;
mod error;
mod model;
mod nav;
mod panel;
mod persist;
mod rows;
mod view;

pub use bind::{apply_document, frame_cap_value, pull_unset};
pub use error::{SettingsPanelError, codes};
pub use model::{
    BUILTIN_TABS, ControlFields, DOCUMENT_VERSION, ExtraControl, ExtraControlKind, ExtraTab, ExtraValue,
    FrameCap, GraphicsFields, LABEL_FAMILY, LightFields, MoodPreset, NUMBER_FAMILY, SettingsDocument,
    SoundFields, WaterFields, builtin_moods, is_builtin_tab, valid_extension_id,
};
pub use nav::{InputDevice, NavEffect, PanelFrame, SettingsNavEvent, SettingsNavInput, frame_for, point};
pub use panel::{
    SettingsHostBridge, SettingsPanel, SettingsPanelDir, SettingsPanelRequest, SettingsViewport,
};
pub use view::publish_settings;

use regia_app::prelude::*;

use crate::interaction::UiEvent;

/// Opt-in settings panel. Adding it does not open the panel and does not insert a clock.
///
/// [`crate::UiPlugin`] does not install this plugin. A game calls [`SettingsPanel::open`] when
/// the player asks for settings.
pub struct SettingsPanelPlugin;

impl Plugin for SettingsPanelPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SettingsPanel>()
            .init_resource::<SettingsPanelDir>()
            .init_resource::<SettingsViewport>()
            .add_message::<SettingsNavEvent>()
            .add_message::<SettingsPanelRequest>()
            .add_message::<UiEvent>();
        view::install(app);
    }
}

#[cfg(test)]
mod tests;
