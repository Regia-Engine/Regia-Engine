// SPDX-License-Identifier: MPL-2.0
//! Cached automatic plans obey installed data before a scene is ready (ADR-11293).
#![cfg(feature = "client")]

use regia_app::prelude::*;
use regia_framework::auto_quality::menu_runtime::MenuQuality;
use regia_framework::auto_quality::{AdapterOverride, AutoQuality, AutoQualityPlugin};
use regia_framework::settings::{GameSettings, GraphicsPreset, SettingsPath, SettingsPlugin};
use regia_render::quality::{AdapterProfile, QualityTier};

#[test]
fn cached_plans_are_capped_before_readiness_and_manual_choices_still_win() {
    let mut app = App::new();
    app.insert_resource(SettingsPath(None))
        .insert_resource(AdapterOverride(AdapterProfile::named(
            "NVIDIA GeForce RTX 3080 Ti",
            0x10de,
            Some(12_288),
        )))
        .insert_resource(MenuQuality::default())
        .add_plugins((MinimalPlugins, SettingsPlugin, AutoQualityPlugin));
    app.update();
    assert_eq!(
        app.world().resource::<GameSettings>().graphics.preset,
        GraphicsPreset::High
    );
    app.world_mut().resource_mut::<MenuQuality>().installed_ceiling = if cfg!(target_os = "android") {
        QualityTier::MobileLow
    } else {
        QualityTier::Low
    };
    assert!(!app.world().resource::<MenuQuality>().scene_ready);
    app.update();
    assert_eq!(
        app.world().resource::<GameSettings>().graphics.preset,
        GraphicsPreset::Low
    );
    assert_eq!(app.world().resource::<AutoQuality>().detections_run(), 1);
    assert!(!app.world().resource::<MenuQuality>().is_benching());
    app.world_mut()
        .resource_mut::<GameSettings>()
        .graphics
        .choose_preset(GraphicsPreset::Ultra);
    app.update();
    assert_eq!(
        app.world().resource::<GameSettings>().graphics.preset,
        GraphicsPreset::Ultra
    );
}
