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
fn the_dry_off_half_life_round_trips_and_an_older_file_loads_without_it() {
    let dir = regia_test_utils::TempDir::new("settings-panel-dry-off");
    let mut panel = panel();
    panel.switch_game("beach", Some(dir.path())).unwrap();
    panel.set_path("water.dry_half_life_s", &json!(2.5)).unwrap();
    for bad in [json!(-1.0), json!("slow")] {
        assert!(panel.set_path("water.dry_half_life_s", &bad).is_err());
    }
    panel.switch_game("forest", Some(dir.path())).unwrap();
    assert_ne!(panel.get_path("water.dry_half_life_s").unwrap(), json!(2.5));
    panel.switch_game("beach", Some(dir.path())).unwrap();
    assert_eq!(panel.get_path("water.dry_half_life_s").unwrap(), json!(2.5));

    // Off (0) is a value of its own, not an unset field.
    panel.set_path("water.dry_half_life_s", &json!(0.0)).unwrap();
    let text = panel.export_ron().unwrap();
    let mut other = SettingsPanel::default();
    other.import_ron(&text).unwrap();
    assert_eq!(other.get_path("water.dry_half_life_s").unwrap(), json!(0.0));

    let older: String = text
        .lines()
        .filter(|line| !line.contains("dry_half_life_s"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(older, text, "the field is written on a line of its own");
    let mut fresh = SettingsPanel::default();
    fresh.import_ron(&older).unwrap();
    assert_eq!(fresh.get_path("water.dry_half_life_s").unwrap(), json!(null));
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

/// A stored file can hold `NaN` and `inf`: they leave the live value alone.
#[test]
fn non_finite_stored_numbers_are_not_applied() {
    let mut doc = SettingsDocument::for_game("beach").unwrap();
    for bad in [f32::NAN, f32::INFINITY] {
        doc.graphics.render_scale = Some(bad);
        doc.graphics.exposure_ev = Some(bad);
        doc.light.hour = Some(bad);
        doc.light.latitude_deg = Some(bad);
        doc.light.fog_density = Some(bad);
        doc.light.fog_color = Some([0.5, bad, 0.5]);
        doc.light.white_balance_kelvin = Some(bad);
        doc.light.tint = Some(bad);
        let (mut settings, mut time) = (RenderSettings::default(), TimeOfDay::default());
        apply_document(&doc, &mut settings, &mut time);
        let (live, clock) = (RenderSettings::default(), TimeOfDay::default());
        assert_eq!(time.hour, clock.hour);
        assert_eq!(time.latitude_deg, clock.latitude_deg);
        assert_eq!(settings.profile.render_scale, live.profile.render_scale);
        assert_eq!(settings.post.exposure_ev, live.post.exposure_ev);
        assert_eq!(settings.fog.density, live.fog.density);
        assert_eq!(settings.fog.color, live.fog.color);
        assert_eq!(
            settings.post.grade.white_balance_kelvin,
            live.post.grade.white_balance_kelvin
        );
        assert_eq!(settings.post.grade.tint, live.post.grade.tint);
    }
}

/// A fog color row reads and writes one channel by path.
#[test]
fn fog_color_channels_read_back() {
    let mut panel = panel();
    assert_eq!(panel.get_path("light.fog_color.1").unwrap(), json!(null));
    panel
        .set_path("light.fog_color", &json!([0.25, 0.5, 0.75]))
        .unwrap();
    for (path, value) in [
        ("light.fog_color.0", 0.25),
        ("panel.light.fog_color.1", 0.5),
        ("light.fog_color.2", 0.75),
    ] {
        assert_eq!(panel.get_path(path).unwrap(), json!(value), "{path}");
    }
    assert_eq!(
        panel.set_path("light.fog_color.0", &json!(1.0)).unwrap(),
        json!(1.0)
    );
    assert!(panel.get_path("light.fog_color.3").is_err());
}

/// The document a panel starts with is blank: opening another game must not save it over the
/// values an earlier run stored.
#[test]
fn an_unedited_document_does_not_overwrite_a_saved_file() {
    let dir = regia_test_utils::TempDir::new("settings-panel-blank");
    let mut first = panel();
    first.set_path("sandbox", &json!(true)).unwrap();
    let start = first.game_id().to_owned();
    first.switch_game("beach", Some(dir.path())).unwrap();
    let mut second = panel();
    assert_eq!(second.game_id(), start);
    second.switch_game("beach", Some(dir.path())).unwrap();
    second.switch_game(&start, Some(dir.path())).unwrap();
    assert_eq!(second.get_path("sandbox").unwrap(), json!(true));
}

#[test]
fn a_loaded_document_reaches_the_renderer() {
    let dir = regia_test_utils::TempDir::new("settings-panel-apply");
    let mut first = panel();
    first.switch_game("beach", Some(dir.path())).unwrap();
    first.set_path("light.hour", &json!(18.5)).unwrap();
    first.switch_game("forest", Some(dir.path())).unwrap();
    let mut world = World::new();
    world.insert_resource(SettingsPanelDir {
        dir: Some(dir.path().to_path_buf()),
    });
    world.insert_resource(TimeOfDay::default());
    world.init_resource::<SettingsPanel>();
    world
        .resource_mut::<SettingsPanel>()
        .switch_game("beach", Some(dir.path()))
        .unwrap();
    publish_settings(&mut world);
    assert_eq!(world.resource::<TimeOfDay>().hour, 18.5);
}

/// A game opened for the first time, filled from the live settings, is still saved on the way out.
#[test]
fn a_new_games_first_values_are_saved() {
    let dir = regia_test_utils::TempDir::new("settings-panel-new");
    let mut world = World::new();
    world.insert_resource(TimeOfDay::default());
    world.insert_resource(RenderSettings::default());
    world.init_resource::<SettingsPanel>();
    let open = |world: &mut World, game: &str| {
        world
            .resource_mut::<SettingsPanel>()
            .switch_game(game, Some(dir.path()))
            .unwrap();
        publish_settings(world);
    };
    open(&mut world, "beach");
    open(&mut world, "forest");
    assert!(dir.path().join("beach.panel.ron").is_file());
}

/// The file is the truth when there is a directory: another writer (the agent, a second run) can
/// change it after this panel cached its text.
#[test]
fn a_changed_file_wins_over_the_cached_text() {
    let dir = regia_test_utils::TempDir::new("settings-panel-file");
    let mut panel = panel();
    panel.switch_game("beach", Some(dir.path())).unwrap();
    panel.set_path("sandbox", &json!(true)).unwrap();
    panel.switch_game("forest", Some(dir.path())).unwrap();
    let file = dir.path().join("beach.panel.ron");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("sandbox: true", "sandbox: false")).unwrap();
    panel.switch_game("beach", Some(dir.path())).unwrap();
    assert_eq!(panel.get_path("sandbox").unwrap(), json!(false));
}

/// A directory with the file's name: the temporary file is written and the replace fails.
#[test]
fn a_failed_save_is_not_remembered_as_saved() {
    let dir = regia_test_utils::TempDir::new("settings-panel-full");
    std::fs::create_dir(dir.path().join("beach.panel.ron")).unwrap();
    let mut memory = std::collections::BTreeMap::new();
    assert!(persist::store_text(Some(dir.path()), &mut memory, "beach", "()").is_err());
    assert!(memory.is_empty(), "{memory:?}");
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 1, "the temporary file is removed");
}

/// Turning a phone or resizing the window changes the layout without an edit.
#[test]
fn a_new_viewport_lays_the_open_panel_out_again() {
    use crate::node::NodeStyle;
    let mut app = App::new();
    app.add_plugins(SettingsPanelPlugin);
    app.world_mut().resource_mut::<SettingsPanel>().open();
    let card = |app: &mut App| {
        app.update();
        let mut nodes = app.world_mut().query::<(&NodeName, &NodeStyle)>();
        nodes
            .iter(app.world())
            .find(|(name, _)| name.0 == "settings.panel")
            .map(|(_, style)| style.0.clone())
            .expect("the card")
    };
    let wide = card(&mut app);
    app.insert_resource(SettingsViewport {
        width: 412.0,
        height: 915.0,
    });
    let narrow = card(&mut app);
    assert_ne!(wide, narrow);
    assert_eq!(card(&mut app), narrow, "steady");
}

/// A `{game}.panel.ron` an earlier session left in `dir`, with the sandbox flag and `edits` set.
fn earlier_session(dir: &std::path::Path, game: &str, edits: &[(&str, serde_json::Value)]) -> String {
    let mut panel = panel();
    panel.switch_game(game, None).unwrap();
    panel.set_path("sandbox", &json!(true)).unwrap();
    for (path, value) in edits {
        panel.set_path(path, value).unwrap();
    }
    let text = panel.export_ron().unwrap();
    std::fs::write(dir.join(format!("{game}.panel.ron")), &text).unwrap();
    text
}

/// A world whose panel saves into `dir`.
fn world_saving_into(dir: &std::path::Path) -> World {
    let mut world = World::new();
    world.init_resource::<SettingsPanel>();
    world.insert_resource(RenderSettings::default());
    world.insert_resource(SettingsPanelDir {
        dir: Some(dir.to_owned()),
    });
    world
}

#[test]
fn switching_to_a_saved_game_loads_its_file_and_never_overwrites_it() {
    let dir = regia_test_utils::TempDir::new("settings-panel-restore");
    let file = dir.path().join("default.panel.ron");
    let saved = earlier_session(dir.path(), "default", &[]);
    let mut world = world_saving_into(dir.path());
    // One idle frame: the document now holds the live renderer's values, none of the player's.
    publish_settings(&mut world);
    let mut panel = world.resource_mut::<SettingsPanel>();
    panel.switch_game("default", Some(dir.path())).unwrap();
    assert!(panel.document().sandbox);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
}

#[test]
fn an_edit_before_the_load_does_not_replace_the_saved_file() {
    let dir = regia_test_utils::TempDir::new("settings-panel-unread");
    let file = dir.path().join("default.panel.ron");
    let saved = earlier_session(dir.path(), "default", &[]);
    let mut world = world_saving_into(dir.path());
    world
        .resource_mut::<SettingsPanel>()
        .set_path("light.hour", &json!(6.0))
        .unwrap();
    publish_settings(&mut world);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    let mut panel = world.resource_mut::<SettingsPanel>();
    panel.switch_game("default", Some(dir.path())).unwrap();
    assert!(
        panel.document().sandbox,
        "the player's file wins over the unread document"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
}

#[test]
fn an_unreadable_file_is_reported_and_kept() {
    let dir = regia_test_utils::TempDir::new("settings-panel-damaged");
    let file = dir.path().join("default.panel.ron");
    std::fs::write(&file, "(version: 99").unwrap();
    let mut world = world_saving_into(dir.path());
    {
        let mut panel = world.resource_mut::<SettingsPanel>();
        let refused = panel.switch_game("default", Some(dir.path()));
        assert_eq!(refused.unwrap_err().code, codes::IO);
        panel.set_path("sandbox", &json!(true)).unwrap();
    }
    publish_settings(&mut world);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "(version: 99");
}

#[test]
fn the_file_wins_over_a_copy_kept_in_memory() {
    let dir = regia_test_utils::TempDir::new("settings-panel-memory");
    earlier_session(dir.path(), "beach", &[]);
    let mut panel = panel();
    panel.switch_game("beach", None).unwrap();
    panel.set_path("light.hour", &json!(6.0)).unwrap();
    panel.switch_game("forest", None).unwrap();
    panel.switch_game("beach", Some(dir.path())).unwrap();
    assert!(panel.document().sandbox);
}

#[test]
fn a_loaded_file_reaches_the_renderer_on_the_next_publish() {
    let dir = regia_test_utils::TempDir::new("settings-panel-apply");
    let file = dir.path().join("beach.panel.ron");
    let saved = earlier_session(dir.path(), "beach", &[("graphics.render_scale", json!(0.5))]);
    let mut world = world_saving_into(dir.path());
    assert_ne!(world.resource::<RenderSettings>().profile.render_scale, 0.5);
    world
        .resource_mut::<SettingsPanel>()
        .switch_game("beach", Some(dir.path()))
        .unwrap();
    publish_settings(&mut world);
    assert_eq!(world.resource::<RenderSettings>().profile.render_scale, 0.5);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        saved,
        "applying a loaded file is not an edit"
    );
}

#[test]
fn a_failed_save_is_retried_until_it_lands() {
    let base = regia_test_utils::TempDir::new("settings-panel-failed-save");
    // A file where the directory should be: every save fails.
    let dir = base.path().join("settings");
    std::fs::write(&dir, b"").unwrap();
    let mut world = world_saving_into(&dir);
    world
        .resource_mut::<SettingsPanel>()
        .set_path("sandbox", &json!(true))
        .unwrap();
    for _ in 0..3 {
        publish_settings(&mut world);
    }
    let blocked = world
        .resource_mut::<SettingsPanel>()
        .switch_game("forest", Some(&dir));
    assert_eq!(blocked.unwrap_err().code, codes::IO);
    assert!(
        world.resource::<SettingsPanel>().document().sandbox,
        "the edit stays open"
    );
    std::fs::remove_file(&dir).unwrap();
    // More frames than the wait between two attempts.
    for _ in 0..200 {
        publish_settings(&mut world);
    }
    let text = std::fs::read_to_string(dir.join("default.panel.ron")).expect("saved on a later frame");
    assert!(text.contains("sandbox: true"));
}

#[test]
fn two_writers_of_one_file_never_share_a_temp_file() {
    let dir = regia_test_utils::TempDir::new("settings-panel-writers");
    let body = |on: bool| {
        let mut panel = panel();
        panel.set_path("sandbox", &json!(on)).unwrap();
        panel.export_ron().unwrap()
    };
    let bodies = [body(true), body(false)];
    std::thread::scope(|scope| {
        for text in &bodies {
            let dir = dir.path();
            scope.spawn(move || {
                let mut memory = std::collections::BTreeMap::new();
                for _ in 0..100 {
                    persist::store_text(Some(dir), &mut memory, "beach", text).expect("every save lands");
                    let read = std::fs::read_to_string(dir.join("beach.panel.ron")).unwrap();
                    assert!(
                        read.contains("sandbox: ") && read.trim_end().ends_with(')'),
                        "a whole file"
                    );
                }
            });
        }
    });
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["beach.panel.ron"], "no temp file is left");
}

#[test]
fn a_drag_saves_when_it_stops_and_not_on_every_frame() {
    let dir = regia_test_utils::TempDir::new("settings-panel-drag");
    let file = dir.path().join("default.panel.ron");
    let mut world = world_saving_into(dir.path());
    let mut writes = 0;
    let mut last = String::new();
    for frame in 1..=20 {
        world
            .resource_mut::<SettingsPanel>()
            .set_path("light.hour", &json!(f64::from(frame) * 0.5))
            .unwrap();
        publish_settings(&mut world);
        let text = std::fs::read_to_string(&file).unwrap();
        writes += u32::from(text != last);
        last = text;
    }
    assert_eq!(
        writes, 1,
        "the first edit is saved at once, the rest of the drag waits"
    );
    publish_settings(&mut world);
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text, world.resource::<SettingsPanel>().export_ron().unwrap());
}

/// The widget and the document agree on the steps of an extra slider whose range starts between
/// two multiples of the step, at both ends and in the middle.
#[test]
fn an_extra_slider_can_be_dragged_when_its_minimum_is_off_the_step() {
    let mut app = App::new();
    app.add_plugins(SettingsPanelPlugin);
    {
        let mut panel = app.world_mut().resource_mut::<SettingsPanel>();
        panel
            .register_tab(ExtraTab {
                id: "tools".into(),
                title: "Tools".into(),
                controls: vec![ExtraControl {
                    id: "size".into(),
                    label: "Size".into(),
                    kind: ExtraControlKind::Slider {
                        min: 1.0,
                        max: 10.0,
                        step: 2.0,
                    },
                }],
            })
            .unwrap();
        panel.open();
        panel.set_path("active_tab", &json!("tools")).unwrap();
    }
    app.update();
    for (fraction, stored) in [(1.0, 9.0), (0.5, 5.0), (0.0, 1.0)] {
        let mut sliders = app
            .world_mut()
            .query::<(Entity, &view::SettingsControlId, &crate::widgets::Slider)>();
        let (target, value) = sliders
            .iter(app.world())
            .find(|(_, id, _)| id.path == "extra.tools.size")
            .map(|(entity, _, slider)| (entity, slider.value_at_fraction(fraction)))
            .expect("size slider");
        app.world_mut()
            .write_message(UiEvent::new(
                target,
                UiEventKind::ValueChanged(UiValue::Number(value)),
            ))
            .expect("ui event queued");
        app.update();
        let got = app
            .world()
            .resource::<SettingsPanel>()
            .get_path("extra.tools.size")
            .unwrap();
        assert_eq!(
            got,
            json!(stored),
            "at fraction {fraction} the slider gives {value}"
        );
    }
}
