// SPDX-License-Identifier: MPL-2.0
//! Panel behavior that does not need a window, a GPU or a golden image.

use regia_app::prelude::{App, Entity, World};
use regia_render::{RenderSettings, TimeOfDay};
use serde_json::json;

use crate::interaction::{TouchTarget, UiEvent, UiEventKind, UiValue};
use crate::node::NodeName;
use crate::text::Text;
use crate::widget_style::UiDensity;

use super::*;

fn panel() -> SettingsPanel {
    SettingsPanel::default()
}

#[test]
fn builtin_tabs_and_moods_are_listed() {
    let listed = panel().list_json();
    let tabs = listed["tabs"].as_array().expect("tabs");
    assert!(tabs.len() >= 6);
    for (id, _) in BUILTIN_TABS {
        assert!(tabs.iter().any(|tab| tab["id"] == *id && tab["builtin"] == true));
    }
    let moods = listed["moods"].as_array().expect("moods");
    for id in ["clear_noon", "dawn", "golden", "dusk", "night", "overcast"] {
        assert!(moods.iter().any(|mood| mood["id"] == id));
    }
}

#[test]
fn quality_tiers_write_different_render_profiles() {
    let mut world = World::new();
    world.init_resource::<SettingsPanel>();
    world
        .resource_mut::<SettingsPanel>()
        .set_path("quality.tier", &json!("MobileLow"))
        .unwrap();
    publish_settings(&mut world);
    let low = world.resource::<RenderSettings>().profile.render_scale;
    world
        .resource_mut::<SettingsPanel>()
        .set_path("quality.tier", &json!("Ultra"))
        .unwrap();
    publish_settings(&mut world);
    let ultra = world.resource::<RenderSettings>().profile.render_scale;
    assert_ne!(low, ultra);
    assert!(world.get_resource::<TimeOfDay>().is_some());
}

#[test]
fn graphics_overlay_survives_a_later_light_edit() {
    let mut world = World::new();
    world.init_resource::<SettingsPanel>();
    world.insert_resource(RenderSettings::default());
    world.insert_resource(TimeOfDay::default());
    world
        .resource_mut::<SettingsPanel>()
        .set_path("graphics.render_scale", &json!(0.5))
        .unwrap();
    publish_settings(&mut world);
    world
        .resource_mut::<SettingsPanel>()
        .set_path("light.hour", &json!(6.0))
        .unwrap();
    publish_settings(&mut world);
    assert_eq!(world.resource::<RenderSettings>().profile.render_scale, 0.5);
    assert_eq!(world.resource::<TimeOfDay>().hour, 6.0);
}

#[test]
fn light_fog_and_grade_write_the_renderer() {
    let mut world = World::new();
    world.init_resource::<SettingsPanel>();
    {
        let mut panel = world.resource_mut::<SettingsPanel>();
        panel.set_path("light.hour", &json!(18.5)).unwrap();
        panel.set_path("light.day_of_year", &json!(200)).unwrap();
        panel.set_path("light.latitude_deg", &json!(12.0)).unwrap();
        panel.set_path("light.fog_enabled", &json!(true)).unwrap();
        panel.set_path("light.fog_density", &json!(0.01)).unwrap();
        panel
            .set_path("light.fog_color", &json!([0.2, 0.3, 0.4]))
            .unwrap();
        panel
            .set_path("light.white_balance_kelvin", &json!(4500.0))
            .unwrap();
        panel.set_path("light.tint", &json!(0.2)).unwrap();
        panel.set_path("graphics.exposure_ev", &json!(1.5)).unwrap();
    }
    publish_settings(&mut world);
    let settings = world.resource::<RenderSettings>();
    assert!(settings.fog.enabled);
    assert_eq!(settings.fog.density, 0.01);
    assert_eq!(settings.fog.color, [0.2, 0.3, 0.4]);
    assert_eq!(settings.post.grade.white_balance_kelvin, 4500.0);
    assert_eq!(settings.post.grade.tint, 0.2);
    assert_eq!(settings.post.exposure_ev, 1.5);
    let time = world.resource::<TimeOfDay>();
    assert_eq!(time.hour, 18.5);
    assert_eq!(time.day_of_year, 200);
    assert_eq!(time.latitude_deg, 12.0);
}

#[test]
fn mood_apply_writes_light_fields() {
    let mut world = World::new();
    world.init_resource::<SettingsPanel>();
    world
        .resource_mut::<SettingsPanel>()
        .apply_preset("mood", "dawn")
        .unwrap();
    publish_settings(&mut world);
    assert!((world.resource::<TimeOfDay>().hour - 6.4).abs() < 1.0e-4);
    assert!(world.resource::<RenderSettings>().fog.enabled);
    assert_eq!(
        world
            .resource::<SettingsPanel>()
            .document()
            .active_mood
            .as_deref(),
        Some("dawn")
    );
}

#[test]
fn extra_tab_and_sandbox_round_trip() {
    let mut panel = panel();
    panel
        .register_tab(ExtraTab {
            id: "tools".into(),
            title: "Tools".into(),
            controls: vec![ExtraControl {
                id: "flag".into(),
                label: "Flag".into(),
                kind: ExtraControlKind::Toggle,
            }],
        })
        .unwrap();
    panel.offer_sandbox(true);
    panel.set_path("active_tab", &json!("tools")).unwrap();
    panel.set_path("extra.tools.flag", &json!(true)).unwrap();
    panel.set_path("sandbox", &json!(true)).unwrap();
    assert_eq!(panel.get_path("extra.tools.flag").unwrap(), json!(true));
    assert_eq!(panel.get_path("sandbox").unwrap(), json!(true));
    assert!(panel.targets().iter().any(|id| id == "sandbox"));
    assert!(panel.targets().iter().any(|id| id == "tab:tools"));
    assert!(
        panel
            .register_tab(ExtraTab {
                id: "quality".into(),
                title: "Nope".into(),
                controls: vec![],
            })
            .is_err()
    );
}

#[test]
fn two_games_persist_apart_and_the_write_is_atomic() {
    let dir = regia_test_utils::TempDir::new("settings-panel");
    let mut panel = panel();
    panel.switch_game("beach", Some(dir.path())).unwrap();
    panel.set_path("sandbox", &json!(true)).unwrap();
    panel.switch_game("forest", Some(dir.path())).unwrap();
    assert_eq!(panel.get_path("sandbox").unwrap(), json!(false));
    panel.switch_game("beach", Some(dir.path())).unwrap();
    assert_eq!(panel.get_path("sandbox").unwrap(), json!(true));
    let file = dir.path().join("beach.panel.ron");
    assert!(file.is_file());
    assert!(!dir.path().join("beach.panel.ron.tmp").exists());
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("sandbox: true"));
}

#[test]
fn memory_store_keeps_games_when_there_is_no_directory() {
    let mut panel = panel();
    panel.switch_game("alpha", None).unwrap();
    panel.set_path("sandbox", &json!(true)).unwrap();
    panel.switch_game("beta", None).unwrap();
    assert!(!panel.document().sandbox);
    panel.switch_game("alpha", None).unwrap();
    assert!(panel.document().sandbox);
}

#[test]
fn navigation_covers_keyboard_mouse_gamepad_and_touch() {
    let mut panel = panel();
    let right = SettingsNavInput::parse(InputDevice::Gamepad, "dpad_right").unwrap();
    panel.navigate(InputDevice::Gamepad, right).unwrap();
    assert_eq!(panel.last_device(), InputDevice::Gamepad);
    assert_ne!(panel.document().active_tab, "quality");
    let up = SettingsNavInput::parse(InputDevice::Keyboard, "arrow_up").unwrap();
    panel.navigate(InputDevice::Keyboard, up).unwrap();
    assert_eq!(panel.last_device(), InputDevice::Keyboard);
    panel.navigate(InputDevice::Mouse, point("tab:light")).unwrap();
    assert_eq!(panel.last_device(), InputDevice::Mouse);
    assert_eq!(panel.document().active_tab, "light");
    panel.navigate(InputDevice::Touch, point("mood:night")).unwrap();
    assert_eq!(panel.last_device(), InputDevice::Touch);
    assert_eq!(panel.document().active_mood.as_deref(), Some("night"));
    assert_eq!(panel.document().light.hour, Some(0.0));
    assert!(SettingsNavInput::parse(InputDevice::Touch, "up").is_none());
    assert!(panel.navigate(InputDevice::Mouse, point("missing")).is_err());
}

#[test]
fn layout_fits_both_demo_viewports() {
    for (width, height) in [(1920.0, 1080.0), (1280.0, 720.0)] {
        let frame = frame_for(width, height);
        assert!(frame.body_h > 0.0, "{width}x{height}");
        assert!(frame.card_w > 0.0 && frame.card_h > 0.0, "{width}x{height}");
        assert!(frame.rows_fit >= 6, "{width}x{height} fits {}", frame.rows_fit);
    }
}

#[test]
fn bad_values_are_refused() {
    let mut panel = panel();
    let tier = panel.set_path("quality.tier", &json!("not-a-tier"));
    assert_eq!(tier.unwrap_err().code, codes::UNKNOWN_PRESET);
    let scale = panel.set_path("graphics.render_scale", &json!(4.0));
    assert_eq!(scale.unwrap_err().code, codes::BAD_VALUE);
    let whole = panel.set_path("panel", &json!({}));
    assert_eq!(whole.unwrap_err().code, codes::BAD_VALUE);
    let game = SettingsPanel::default().switch_game("bad id", None);
    assert_eq!(game.unwrap_err().code, codes::BAD_GAME_ID);
    let mood = panel.apply_preset("mood", "no-such-mood");
    assert_eq!(mood.unwrap_err().code, codes::UNKNOWN_PRESET);
    let kind = panel.apply_preset("weather", "dawn");
    assert_eq!(kind.unwrap_err().code, codes::BAD_PARAMS);
}

#[test]
fn closed_plugin_does_not_insert_a_clock_or_cover_the_screen() {
    let mut app = App::new();
    app.add_plugins(SettingsPanelPlugin);
    app.update();
    let world = app.world();
    assert!(!world.resource::<SettingsPanel>().is_open());
    assert!(world.get_resource::<TimeOfDay>().is_none());
    assert!(world.get_resource::<RenderSettings>().is_none());
}

#[test]
fn open_panel_builds_a_tree_with_the_design_fonts() {
    let mut app = App::new();
    app.add_plugins(SettingsPanelPlugin);
    app.world_mut().resource_mut::<SettingsPanel>().open();
    app.update();
    let mut names = app.world_mut().query::<&NodeName>();
    assert!(names.iter(app.world()).any(|name| name.0 == "settings.panel"));
    let mut text = app.world_mut().query::<&Text>();
    let mut geist = false;
    let mut mono = false;
    for node in text.iter(app.world()) {
        for span in &node.spans {
            if span.style.family.as_deref() == Some(LABEL_FAMILY) {
                geist = true;
            }
            if span.style.family.as_deref() == Some(NUMBER_FAMILY) {
                mono = true;
            }
        }
    }
    assert!(geist);
    assert!(mono);
    let mut touch = app.world_mut().query::<&TouchTarget>();
    let min = UiDensity::Comfortable.touch_min();
    assert!(touch.iter(app.world()).any(|target| target.min_px == min));
}

#[test]
fn slider_event_writes_the_hour() {
    let mut app = App::new();
    app.add_plugins(SettingsPanelPlugin);
    {
        let mut panel = app.world_mut().resource_mut::<SettingsPanel>();
        panel.open();
        panel.set_path("active_tab", &json!("light")).unwrap();
    }
    app.update();
    let mut controls = app.world_mut().query::<(Entity, &view::SettingsControlId)>();
    let target = controls
        .iter(app.world())
        .find(|(_, id)| id.path == "light.hour")
        .map(|(entity, _)| entity)
        .expect("hour slider");
    app.world_mut()
        .write_message(UiEvent::new(
            target,
            UiEventKind::ValueChanged(UiValue::Number(7.0)),
        ))
        .expect("ui event queued");
    app.update();
    assert_eq!(
        app.world().resource::<SettingsPanel>().document().light.hour,
        Some(7.0)
    );
}
