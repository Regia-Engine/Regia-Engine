// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::editor_prefs::{EditorPreferences, PrefValue, THEME_CHOICES};
use regia_agent::protocol::INVALID_PARAMS;

fn theme(name: &str) -> ThemeTokens {
    match crate::theme::builtin_editor_theme(name) {
        Ok((tokens, _)) => tokens,
        Err(err) => panic!("{name}: {err}"),
    }
}

#[test]
fn every_asset_kind_maps_to_an_icon() {
    for path in [
        "a.level.ron",
        "a.prefab.ron",
        "a.glb",
        "a.png",
        "a.material.ron",
        "a.ogg",
        "a.txt",
    ] {
        let kind = crate::asset_search::asset_type(path);
        assert!(
            ASSET_KIND_ICONS.iter().any(|(name, _)| *name == kind),
            "asset type {kind} has no icon"
        );
    }
    for kind in crate::asset_open::OPEN_KINDS {
        assert!(
            ASSET_KIND_ICONS.iter().any(|(name, _)| *name == kind.name),
            "open kind {} has no icon",
            kind.name
        );
    }
    let mut names: Vec<&str> = ASSET_KIND_ICONS.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(
        names.len(),
        ASSET_KIND_ICONS.len(),
        "an asset kind is listed twice"
    );
    assert_eq!(for_asset_kind("sound_cue"), IconId::AudioGraph);
    assert_eq!(for_asset_kind("no_such_kind"), IconId::File);
}

#[test]
fn icon_names_are_unique_and_every_icon_fits_the_grid() {
    let mut names: Vec<&str> = IconId::ALL.iter().map(|id| id.name()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), IconId::ALL.len());
    for id in IconId::ALL {
        assert_eq!(IconId::from_name(id.name()), Some(*id));
        assert!(!id.prims().is_empty(), "{} draws nothing", id.name());
        let bounds = grid_bounds(*id);
        assert!(
            bounds.min.x >= 0.0 && bounds.min.y >= 0.0 && bounds.max.x <= GRID && bounds.max.y <= GRID,
            "{} leaves the grid: {bounds:?}",
            id.name()
        );
    }
    for family in IconFamily::ALL {
        assert!(
            IconId::ALL.iter().any(|id| id.family() == family),
            "{} has no icon",
            family.name()
        );
    }
}

/// Icons are vector shapes in points: at three times the size every shape's bounds and every
/// stroke are three times as large, so egui tessellates them at the screen's pixel density.
#[test]
fn icons_scale_with_their_rect_so_they_stay_crisp_at_any_ui_scale() {
    let small = Rect::from_min_size(Pos2::ZERO, egui::vec2(16.0, 16.0));
    let large = Rect::from_min_size(Pos2::ZERO, egui::vec2(48.0, 48.0));
    for id in IconId::ALL {
        let a = shapes(*id, small, Color32::WHITE);
        let b = shapes(*id, large, Color32::WHITE);
        assert_eq!(a.len(), b.len());
        for (sa, sb) in a.iter().zip(&b) {
            assert!(
                !matches!(sa, Shape::Mesh(_)),
                "{} uses a textured mesh",
                id.name()
            );
            let (ra, rb) = (sa.visual_bounding_rect(), sb.visual_bounding_rect());
            for (x, y) in [
                (ra.min.x, rb.min.x),
                (ra.min.y, rb.min.y),
                (ra.max.x, rb.max.x),
                (ra.max.y, rb.max.y),
            ] {
                assert!((x * 3.0 - y).abs() < 0.01, "{}: {ra:?} vs {rb:?}", id.name());
            }
        }
    }
}

/// Every family stays at or above the non-text contrast floor on every built-in theme, light
/// and dark, at the default saturation and at both ends of the saturation range.
#[test]
fn light_themes_keep_every_icon_family_readable() {
    let mut saw_light = 0;
    for name in THEME_CHOICES {
        let tokens = theme(name);
        if is_light(&tokens) {
            saw_light += 1;
        }
        let panel = over(tokens.panel, Color32::BLACK);
        for saturation in [0.0, 1.0, 2.0] {
            for family in IconFamily::ALL {
                let color = family_color(family, &tokens, saturation, IconSurface::Panel);
                let contrast = contrast_ratio(color, panel);
                assert!(
                    contrast >= MIN_ICON_CONTRAST,
                    "{} on {name} at saturation {saturation}: {contrast:.2}",
                    family.name()
                );
            }
        }
    }
    assert!(saw_light >= 2, "paper and regia-light are light looks");
}

#[test]
fn light_themes_recolor_families_and_the_viewport_keeps_dark_colors() {
    let paper = theme("paper");
    let dark = theme("default");
    assert!(is_light(&paper));
    assert!(!is_light(&dark));
    for family in IconFamily::ALL {
        let Some(authored) = family.dark_color() else {
            assert_eq!(family_color(family, &paper, 1.0, IconSurface::Panel), paper.text);
            continue;
        };
        assert_eq!(family_color(family, &dark, 1.0, IconSurface::Panel), authored);
        assert_eq!(
            family_color(family, &paper, 1.0, IconSurface::Panel),
            crate::icon_colors::light_variant(authored),
            "{} on paper uses its light partner",
            family.name()
        );
        assert_eq!(family_color(family, &paper, 1.0, IconSurface::Viewport), authored);
    }
}

#[test]
fn the_saturation_pref_desaturates_icons() {
    let mut world = World::new();
    world.insert_resource(ThemeTokens::regia_default());
    assert!(
        (saturation(&world) - 1.0).abs() < f32::EPSILON,
        "no prefs: authored colors"
    );
    let mut prefs = EditorPreferences::default();
    assert!(
        (prefs.float(SATURATION_PREF) - 1.0).abs() < f64::EPSILON,
        "default 1"
    );
    if let Err(err) = prefs.set(SATURATION_PREF, &PrefValue::Float(0.0)) {
        panic!("{err}");
    }
    assert!(
        prefs.set(SATURATION_PREF, &PrefValue::Float(2.5)).is_err(),
        "above the range"
    );
    world.insert_resource(prefs);
    assert!(saturation(&world).abs() < f32::EPSILON, "the preference is read");
    let gray = icon_color(
        IconId::Cube,
        crate::theme::tokens(&world),
        saturation(&world),
        IconSurface::Viewport,
    );
    assert_eq!(gray.r(), gray.g());
    assert_eq!(gray.g(), gray.b());
    let report = match icon_set_method(&mut world, &json!({ "surface": "viewport" })) {
        Ok(report) => report,
        Err(err) => panic!("{}", err.message),
    };
    assert_eq!(report["saturation"], json!(0.0));
}

#[test]
fn the_icon_set_method_reports_families_icons_and_maps() {
    let mut world = World::new();
    world.insert_resource(ThemeTokens::regia_default());
    crate::agent_ext::install(&mut world);
    let call = |world: &mut World, params: Value| match regia_agent::call_local(
        world,
        "editor.icon_set",
        params,
        None,
    ) {
        regia_agent::LocalReply::Done(result) => result,
        regia_agent::LocalReply::Pending(_) => {
            panic!("the icon set report must answer synchronously")
        }
    };
    let report = match call(&mut world, json!({ "theme": "paper" })) {
        Ok(report) => report,
        Err(err) => panic!("{}", err.message),
    };
    assert_eq!(report["light"], json!(true));
    assert_eq!(report["theme"], json!("paper"));
    let families = report["families"].as_array().map_or(0, Vec::len);
    assert_eq!(families, IconFamily::ALL.len());
    for family in report["families"].as_array().into_iter().flatten() {
        let contrast = family["contrast"].as_f64().unwrap_or(0.0);
        assert!(contrast >= f64::from(MIN_ICON_CONTRAST) - 0.005, "{family}");
    }
    assert_eq!(report["icons"].as_array().map_or(0, Vec::len), IconId::ALL.len());
    assert_eq!(
        report["kind_icons"].as_array().map_or(0, Vec::len),
        crate::kind_icons::ICONS.len()
    );
    assert_eq!(
        report["asset_kinds"].as_array().map_or(0, Vec::len),
        ASSET_KIND_ICONS.len()
    );
    let current = match call(&mut world, json!({})) {
        Ok(report) => report,
        Err(err) => panic!("{}", err.message),
    };
    assert_eq!(current["light"], json!(false));
    assert_eq!(current["theme"], json!("current"));
    for bad in [
        json!({ "surface": "sky" }),
        json!({ "surface": 3 }),
        json!({ "theme": "no-such-theme" }),
        json!({ "saturation": 3.0 }),
        json!({ "saturation": "high" }),
    ] {
        match call(&mut world, bad.clone()) {
            Ok(report) => panic!("{bad} was accepted: {report}"),
            Err(err) => assert_eq!(err.code, INVALID_PARAMS, "{bad}"),
        }
    }
}

#[test]
fn for_asset_path_maps_specific_open_kinds_and_search_types() {
    for (path, expected) in [
        ("assets/main.level.ron", IconId::Level),
        ("assets/props/crate.prefab.ron", IconId::Prefab),
        ("assets/hero.glb", IconId::Cube),
        ("assets/tex/albedo.png", IconId::Texture),
        ("assets/audio/jump.ogg", IconId::Sound),
        ("assets/audio/gun.cue.ron", IconId::AudioGraph),
        ("assets/audio/patch.audiopatch.ron", IconId::AudioGraph),
        ("assets/ui/hud.ui.ron", IconId::UiLayout),
        ("assets/ui/fade.uianim.ron", IconId::UiMotion),
        ("assets/data/items.table.ron", IconId::Table),
        ("assets/data/falloff.curves.ron", IconId::Curve),
        ("assets/ai/guard.bt.ron", IconId::DecisionTree),
        ("assets/logic/door.logic.ron", IconId::Graph),
        ("assets/mat/red.material.ron", IconId::Material),
        ("assets/anim/hero.animgraph.ron", IconId::Anim),
        ("assets/anim/hero.riggraph.ron", IconId::Rig),
        ("assets/cine/intro.seq.ron", IconId::Sequence),
        ("assets/notes.txt", IconId::File),
    ] {
        assert_eq!(for_asset_path(path), expected, "{path}");
    }
}

#[test]
fn icon_color_on_keeps_selected_tiles_and_custom_kinds_readable_on_every_theme() {
    let bright_yellow = Color32::from_rgb(0xff, 0xc8, 0x00);
    for name in THEME_CHOICES {
        let tokens = theme(name);
        let panel = over(tokens.panel, Color32::BLACK);
        let surfaces = [
            ("panel", panel, tokens.text),
            ("shade", over(tokens.shade, panel), tokens.text),
            ("selection", over(tokens.signal, panel), tokens.on_signal),
        ];
        for (label, bg, fg) in surfaces {
            for sat in [0.0, 1.0, 2.0] {
                for family in IconFamily::ALL {
                    let color = family_color_on(family, tokens.panel, sat, bg, fg);
                    let ratio = contrast_ratio(color, bg);
                    assert!(
                        ratio >= MIN_ICON_CONTRAST,
                        "{name} / {label} / {} at sat={sat}: {color:?} on {bg:?} contrast {ratio:.2}",
                        family.name()
                    );
                }
                let kind_col = resolve_color_on(bright_yellow, sat, bg, fg);
                let ratio = contrast_ratio(kind_col, bg);
                assert!(
                    ratio >= MIN_ICON_CONTRAST,
                    "{name} / {label} / custom kind at sat={sat}: {kind_col:?} on {bg:?} contrast {ratio:.2}"
                );
            }
        }
    }
}
