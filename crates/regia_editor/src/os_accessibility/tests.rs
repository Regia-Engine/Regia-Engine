// SPDX-License-Identifier: MPL-2.0
//! The editor follows the OS accessibility settings live, the user's preferences beat them, and
//! the agent can read and simulate both (ADR-16831).

use super::*;
use crate::brand_motion::{self, MotionSettings};
use crate::editor_prefs;
use crate::theme::ThemeTokens;

const LOUD: OsAccessibilitySettings = OsAccessibilitySettings {
    high_contrast: Some(true),
    text_scale: Some(1.5),
    reduced_motion: Some(true),
};

/// What the shell does with the preferences at the start of a frame.
fn frame(ctx: &egui::Context, world: &mut World) -> Vec<&'static str> {
    let changed = editor_prefs::apply_prefs(Some(ctx), world);
    crate::theme::sync(ctx, world);
    brand_motion::sync(ctx, world);
    changed
}

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(EditorPreferences::default());
    world
}

fn body(ctx: &egui::Context) -> f32 {
    ctx.global_style().text_styles[&egui::TextStyle::Body].size
}

fn set(world: &mut World, key: &str, value: PrefValue) {
    world
        .resource_mut::<EditorPreferences>()
        .set(key, &value)
        .expect("a valid preference");
}

fn reset(world: &mut World, key: &str) {
    world
        .resource_mut::<EditorPreferences>()
        .reset(key)
        .expect("a known preference");
}

fn call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (_, run) = methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.os_accessibility")
        .expect("the method is listed");
    run(world, params)
}

#[test]
fn an_os_change_updates_contrast_text_and_motion_in_the_same_frame() {
    let ctx = egui::Context::default();
    let mut world = world();
    frame(&ctx, &mut world);
    let text = body(&ctx);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::regia_default());
    assert!(!world.resource::<MotionSettings>().reduced_motion);

    assert!(report(&mut world, LOUD));
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::high_contrast());
    assert!((body(&ctx) - text * 1.5).abs() < 1e-3, "{} vs {text}", body(&ctx));
    assert!(world.resource::<MotionSettings>().reduced_motion);

    // And back, without a restart.
    assert!(report(&mut world, OsAccessibilitySettings::default()));
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::regia_default());
    assert!((body(&ctx) - text).abs() < 1e-3);
    assert!(!world.resource::<MotionSettings>().reduced_motion);
}

#[test]
fn an_unchanged_os_value_applies_nothing() {
    let ctx = egui::Context::default();
    let mut world = world();
    report(&mut world, LOUD);
    frame(&ctx, &mut world);
    assert!(!report(&mut world, LOUD));
    assert_eq!(frame(&ctx, &mut world), Vec::<&str>::new());
}

#[test]
fn an_override_beats_the_os_and_clearing_it_returns_to_the_os_value() {
    let ctx = egui::Context::default();
    let mut world = world();
    frame(&ctx, &mut world);
    let text = body(&ctx);
    report(&mut world, LOUD);
    // Each override is the preference's default, so only being set tells it from an unset one.
    set(&mut world, THEME_PREF, PrefValue::Text("default".into()));
    set(&mut world, TEXT_SCALE_PREF, PrefValue::Float(1.0));
    set(&mut world, REDUCED_MOTION_PREF, PrefValue::Bool(false));
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::regia_default());
    assert!((body(&ctx) - text).abs() < 1e-3);
    assert!(!world.resource::<MotionSettings>().reduced_motion);
    let prefs = world.resource::<EditorPreferences>();
    for key in OS_FOLLOWING_PREFS {
        assert_eq!(source(prefs, &LOUD, key), PrefSource::User, "{key}");
    }

    for key in OS_FOLLOWING_PREFS {
        reset(&mut world, key);
    }
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::high_contrast());
    assert!((body(&ctx) - text * 1.5).abs() < 1e-3);
    assert!(world.resource::<MotionSettings>().reduced_motion);
    let prefs = world.resource::<EditorPreferences>();
    for key in OS_FOLLOWING_PREFS {
        assert_eq!(source(prefs, &LOUD, key), PrefSource::Os, "{key}");
    }
}

#[test]
fn an_override_equal_to_the_default_survives_a_restart() {
    let mut prefs = EditorPreferences::default();
    assert!(
        prefs
            .set(REDUCED_MOTION_PREF, &PrefValue::Bool(false))
            .expect("a bool"),
        "unset to set is a change"
    );
    let (loaded, diagnostics) = EditorPreferences::from_text(&prefs.to_text()).expect("own file");
    assert_eq!(diagnostics, Vec::<String>::new());
    assert!(!loaded.is_default(REDUCED_MOTION_PREF));
    assert!(!reduced_motion(&loaded, &LOUD));
    // A preference that follows nothing is still dropped at its default.
    let mut prefs = EditorPreferences::default();
    prefs
        .set("appearance.ui_scale", &PrefValue::Float(1.0))
        .expect("in range");
    assert!(prefs.is_default("appearance.ui_scale"));
}

#[test]
fn a_saved_theme_counts_as_a_theme_choice() {
    let mut prefs = EditorPreferences::default();
    assert_eq!(theme_choice(&prefs, &LOUD), HIGH_CONTRAST_THEME);
    prefs
        .set(CUSTOM_THEME_PREF, &PrefValue::Text("Mine".into()))
        .expect("a name");
    assert_eq!(theme_choice(&prefs, &LOUD), "default");
    assert_eq!(source(&prefs, &LOUD, THEME_PREF), PrefSource::User);
}

#[test]
fn the_os_text_size_is_held_to_the_preference_range() {
    let prefs = EditorPreferences::default();
    let os = |scale| OsAccessibilitySettings {
        text_scale: Some(scale),
        ..OsAccessibilitySettings::default()
    };
    assert_eq!(text_scale(&prefs, &os(1.2)), 1.2);
    assert_eq!(text_scale(&prefs, &os(0.5)), 0.8);
    assert_eq!(text_scale(&prefs, &os(3.0)), 2.0);
    assert_eq!(text_scale(&prefs, &OsAccessibilitySettings::default()), 1.0);
}

#[test]
fn the_agent_reads_the_settings_and_simulates_an_os_change() {
    let ctx = egui::Context::default();
    let mut world = world();
    frame(&ctx, &mut world);
    let quiet = call(&mut world, &json!({})).expect("reads");
    assert_eq!(quiet["simulated"], false);
    assert_eq!(quiet["os"]["high_contrast"], Value::Null);
    assert_eq!(quiet["prefs"][THEME_PREF]["source"], "default");

    let out = call(
        &mut world,
        &json!({ "simulate": { "high_contrast": true, "text_scale": 1.5, "reduced_motion": true } }),
    )
    .expect("simulates");
    assert_eq!(out["simulated"], true);
    assert_eq!(out["reported"]["high_contrast"], Value::Null);
    assert_eq!(
        out["prefs"][TEXT_SCALE_PREF],
        json!({ "override": null, "effective": 1.5, "source": "os" })
    );
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::high_contrast());
    assert!(world.resource::<MotionSettings>().reduced_motion);

    set(&mut world, REDUCED_MOTION_PREF, PrefValue::Bool(false));
    let out = call(&mut world, &json!({})).expect("reads");
    assert_eq!(
        out["prefs"][REDUCED_MOTION_PREF],
        json!({ "override": false, "effective": false, "source": "user" })
    );

    let out = call(&mut world, &json!({ "clear": true })).expect("clears");
    assert_eq!(out["simulated"], false);
    frame(&ctx, &mut world);
    assert_eq!(*crate::theme::tokens(&world), ThemeTokens::regia_default());

    let err = call(&mut world, &json!({ "simulate": { "contrast": true } })).expect_err("unknown field");
    assert_eq!(err.data.expect("an error code")["code"], "bad_os_accessibility");
}

#[test]
fn the_edited_worlds_own_os_value_is_left_alone() {
    let mut world = world();
    world.init_resource::<OsAccessibility>();
    report(&mut world, LOUD);
    assert_eq!(
        world.resource::<OsAccessibility>().current(),
        OsAccessibilitySettings::default()
    );
}
