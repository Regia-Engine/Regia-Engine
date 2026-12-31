// SPDX-License-Identifier: MPL-2.0
//! Secondary text reaches 4.5:1 on every surface of every theme, and the agent can set a theme's
//! accent seed and read the derived tokens back.

use egui::Color32;
use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::a11y_audit::{contrast_ratio, editor_contrast};
use regia_editor::design_tokens::{builtin_brand_tokens, theme_tokens_from_resolved};
use regia_editor::theme::{ThemeTokens, visuals};
use regia_editor::ui_roles::UiRoles;
use regia_ui::design_tokens::{DesignTokenFile, UiThemeTokens};
use serde_json::{Value, json};

/// WCAG 2 AA for body-size text.
const TEXT: f32 = 4.5;

/// The game UI surfaces, as token keys.
const UI_SURFACES: [&str; 5] = [
    "color.bg",
    "color.surface",
    "color.surface-raised",
    "color.surface-overlay",
    "color.surface-sunken",
];

/// The brand surfaces and control fills text is drawn on, as token keys.
const BRAND_SURFACES: [&str; 10] = [
    "surface.ground",
    "surface.panel",
    "surface.raised",
    "surface.well",
    "surface.shade",
    "surface.code",
    "widget.idle",
    "widget.hover",
    "widget.pressed",
    "widget.open",
];

/// Every look the editor can wear: the brand modes, the game UI token modes projected into the
/// editor, and the bridged game UI themes.
fn editor_looks() -> Vec<(String, ThemeTokens)> {
    let mut out = Vec::new();
    for file in [builtin_brand_tokens(), DesignTokenFile::builtin_ui()] {
        for mode in file.mode_names() {
            let resolved = file.resolve_mode(Some(&mode)).expect("a built-in mode resolves");
            out.push((
                format!("{}/{mode}", file.name),
                theme_tokens_from_resolved(&resolved, &ThemeTokens::regia_classic()),
            ));
        }
    }
    for name in [
        "regia-dark",
        "regia-light",
        "regia-high-contrast",
        "regia-light-high-contrast",
    ] {
        let roles = UiRoles::builtin(name).unwrap_or_else(|| panic!("no built-in theme {name}"));
        let tokens = ThemeTokens::from_ui_roles(&roles).expect("the theme bridges");
        out.push((format!("ui:{name}"), tokens));
    }
    out
}

fn surfaces(t: &ThemeTokens) -> [(&'static str, Color32); 10] {
    let w = &t.widgets;
    [
        ("ground", t.ground),
        ("raised", t.raised),
        ("panel", t.panel),
        ("well", t.well),
        ("shade", t.shade),
        ("idle", w.idle),
        ("hover", w.hover),
        ("pressed", w.pressed),
        ("open", w.open),
        ("code", w.code),
    ]
}

#[test]
fn secondary_text_reads_on_every_surface_of_every_editor_look() {
    let mut failing = Vec::new();
    let mut checked = 0;
    for (look, tokens) in editor_looks() {
        let roles = [
            ("muted", tokens.muted),
            ("weak", visuals(&tokens).weak_text_color()),
        ];
        for (role, ink) in roles {
            for (surface, fill) in surfaces(&tokens) {
                checked += 1;
                let ratio = contrast_ratio(ink, fill);
                if ratio < TEXT {
                    failing.push(format!("{look}: {role} on {surface} {ratio:.2}"));
                }
            }
        }
    }
    assert_eq!(checked, 12 * 2 * 10);
    assert!(failing.is_empty(), "{} below 4.5:1: {failing:#?}", failing.len());
}

#[test]
fn secondary_text_reads_on_every_surface_token_and_the_files_declare_each_pair() {
    let mut problems = Vec::new();
    for (file, ink, surfaces) in [
        (builtin_brand_tokens(), "text.muted", BRAND_SURFACES.as_slice()),
        (
            DesignTokenFile::builtin_ui(),
            "color.text-muted",
            UI_SURFACES.as_slice(),
        ),
    ] {
        for mode in file.mode_names() {
            let resolved = file.resolve_mode(Some(&mode)).expect("a built-in mode resolves");
            for surface in surfaces {
                let ratio = regia_ui::theme_color_ops::contrast_ratio(
                    resolved.color(ink).expect("secondary text"),
                    resolved.color(surface).expect("a surface"),
                );
                if ratio < TEXT {
                    problems.push(format!("{} {mode}: {ink} on {surface} {ratio:.2}", file.name));
                }
                let declared = file.contrast_pairs.iter().any(|pair| {
                    pair.foreground == ink && pair.background == *surface && pair.applies_to_mode(&mode)
                });
                if !declared {
                    problems.push(format!("{} {mode}: {ink} on {surface} not declared", file.name));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}: {problems:#?}", problems.len());
}

#[test]
fn the_editor_contrast_report_covers_secondary_text_on_every_surface() {
    let rows = editor_contrast(&ThemeTokens::regia_default());
    let missing: Vec<&str> = [
        "ground", "raised", "panel", "well", "shade", "idle", "hover", "pressed", "open", "code",
    ]
    .into_iter()
    .filter(|surface| !rows.iter().any(|row| row.pair == format!("muted on {surface}")))
    .collect();
    assert!(missing.is_empty(), "no `muted on` row for {missing:?}");
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    if world.get_resource::<AgentExtension>().is_none() {
        regia_editor::agent_ext::install(world);
    }
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method(method) else {
        return Err(format!("{method} is not registered"));
    };
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

/// The value of one token of the brand theme, read through the agent.
fn token(world: &mut World, mode: &str, key: &str) -> Result<String, String> {
    let row = call(
        world,
        "editor.theme_tokens",
        json!({ "action": "resolve", "theme": "regia-brand", "mode": mode, "key": key }),
    )?;
    Ok(row["value"].as_str().unwrap_or_default().to_owned())
}

#[test]
fn an_agent_sets_the_accent_seed_and_reads_the_derived_tokens_back() {
    let mut world = World::new();
    let shipped = token(&mut world, "dark", "accent.signal").expect("shipped accent");
    let set = call(
        &mut world,
        "editor.theme_set_accent",
        json!({ "theme": "regia-brand", "seed": "#e0487a" }),
    )
    .expect("editor.theme_set_accent");
    assert_eq!(set["theme"], json!("regia-brand"));
    assert_eq!(set["seed"], json!("#e0487a"));
    assert_eq!(set["applied"], json!(true));

    assert_eq!(token(&mut world, "dark", "accent.seed").as_deref(), Ok("#e0487a"));
    for key in [
        "accent.signal",
        "accent.on_signal",
        "accent.hover",
        "accent.on_hover",
        "accent.pressed",
        "accent.on_pressed",
        "accent.selection",
        "accent.focus_ring",
        "accent.link",
    ] {
        let read = token(&mut world, "dark", key).unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(set["roles"][key], json!(read), "{key}");
    }
    let signal = token(&mut world, "dark", "accent.signal").expect("derived accent");
    assert_ne!(signal, shipped);
    let tokens = world.resource::<ThemeTokens>().clone();
    assert_eq!(
        format!(
            "#{:02x}{:02x}{:02x}",
            tokens.signal.r(),
            tokens.signal.g(),
            tokens.signal.b()
        ),
        signal,
        "the running editor wears the derived accent"
    );
    let report = call(
        &mut world,
        "editor.theme_contrast_report",
        json!({ "theme": "regia-brand" }),
    )
    .expect("report");
    assert_eq!(report["failures"], json!([]));

    call(
        &mut world,
        "editor.theme_set_accent",
        json!({ "theme": "regia-brand", "seed": null }),
    )
    .expect("clear the seed");
    assert_eq!(token(&mut world, "dark", "accent.signal"), Ok(shipped));
    assert_eq!(
        token(&mut world, "dark", "accent.seed"),
        Err("theme_unknown_token".to_owned())
    );
}

#[test]
fn a_seed_for_one_mode_leaves_the_others_alone_and_bad_input_is_named() {
    let mut world = World::new();
    let dark = token(&mut world, "dark", "accent.signal").expect("dark accent");
    call(
        &mut world,
        "editor.theme_set_accent",
        json!({ "theme": "regia-brand", "mode": "light", "seed": "#7a2f9e" }),
    )
    .expect("seed the light mode");
    assert_eq!(token(&mut world, "dark", "accent.signal"), Ok(dark));
    assert_eq!(
        token(&mut world, "light", "accent.signal").as_deref(),
        Ok("#7a2f9e")
    );
    for (params, code) in [
        (json!({ "seed": "teal-ish" }), "theme_bad_param"),
        (json!({}), "theme_bad_param"),
        (json!({ "theme": "nope", "seed": "#112233" }), "theme_unknown"),
        (json!({ "mode": "nope", "seed": "#112233" }), "theme_unknown_mode"),
    ] {
        assert_eq!(
            call(&mut world, "editor.theme_set_accent", params.clone()),
            Err(code.to_owned()),
            "{params}"
        );
    }
}
