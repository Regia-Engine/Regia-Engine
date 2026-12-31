// SPDX-License-Identifier: MPL-2.0
//! Editor optional CJK and Indic script font pack tests (ADR-15348):
//! - Editor `egui::FontDefinitions` draws `ja`, `zh`, `ko`, `hi`, `bn`, and `ta` strings
//!   with the optional pack installed, while `bn`/`ta` are absent from the base table.
//! - `editor.script_fonts` inspects, installs, loads into the viewport `TextSystem`,
//!   reports clear missing-pack messages, and uninstalls cleanly.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use egui::epaint::text::{FontId, Fonts, TextOptions};
use regia_ecs::prelude::World;
use regia_editor::loc_panel;
use regia_editor::theme::{self, FontSet};
use regia_ui::script_pack::{SCRIPT_PACK_ID, evaluate_locale_coverage};
use regia_ui::text::TextSystem;
use serde_json::json;

fn workspace_pack_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("font-packs")
        .join(SCRIPT_PACK_ID)
}

fn egui_draws_all(fonts: &mut Fonts, text: &str) -> bool {
    let font = FontId::proportional(16.0);
    let cell = |fonts: &mut Fonts, ch: char| {
        let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
            ch.to_string(),
            font.clone(),
            egui::Color32::WHITE,
        );
        galley
            .rows
            .first()
            .and_then(|row| row.row.glyphs.first())
            .map(|g| {
                [
                    g.uv_rect.min[0],
                    g.uv_rect.min[1],
                    g.uv_rect.max[0],
                    g.uv_rect.max[1],
                ]
            })
    };
    let replacement = cell(fonts, '◻');
    text.chars()
        .filter(|c| !c.is_whitespace())
        .all(|ch| fonts.has_glyph(&font, ch) || cell(fonts, ch).is_some_and(|own| Some(own) != replacement))
}

#[test]
fn editor_font_table_draws_cjk_and_indic_with_optional_pack_and_omits_bn_ta_from_base() {
    let base_defs = theme::font_definitions(&FontSet::brand());
    let mut base_fonts = Fonts::new(TextOptions::default(), base_defs);
    assert!(
        !egui_draws_all(&mut base_fonts, "বাংলা স্বাগতম"),
        "base editor font table must not embed Bengali"
    );
    assert!(
        !egui_draws_all(&mut base_fonts, "தமிழ் வணக்கம்"),
        "base editor font table must not embed Tamil"
    );

    let pack_dir = workspace_pack_dir();
    for (locale, sample) in [
        ("ja", "日本語の設定画面を開いて鬱陶しい鍵を確認する"),
        ("zh-Hans", "简体中文设置界面与渲染测试"),
        ("zh-Hant", "繁體中文設定畫面與儲存檔案"),
        ("ko", "한국어 설정 화면과 韓國語 텍스트"),
        ("hi", "नमस्ते दुनिया क्षत्रिय ज्ञान"),
        ("bn", "বাংলা স্বাগতম যুক্তাক্ষর বিজ্ঞান"),
        ("ta", "தமிழ் வணக்கம் க்ஷ கூட்டம்"),
    ] {
        let defs = theme::font_definitions_with_script_pack(
            egui::FontDefinitions::default(),
            &FontSet::brand(),
            &pack_dir,
            locale,
        );
        let mut fonts = Fonts::new(TextOptions::default(), defs);
        assert!(
            egui_draws_all(&mut fonts, sample),
            "editor font table with script pack failed to draw {locale} sample {sample:?}"
        );
    }
}

#[test]
fn editor_script_fonts_agent_installs_loads_and_uninstalls_pack() {
    let methods = loc_panel::methods();
    let (_, handler) = methods
        .iter()
        .find(|(s, _)| s.name == "editor.script_fonts")
        .expect("editor.script_fonts method registered");

    let tmp = regia_test_utils::unique_temp_dir("editor_script_fonts_agent");
    let install_dir = tmp.join("pack");
    let source_dir = workspace_pack_dir();

    let mut world = World::new();
    world.insert_resource(TextSystem::embedded_only());

    // Status before install: reports missing pack and clear message for Bengali.
    let before = handler(
        &mut world,
        &json!({
            "action": "status",
            "locale": "bn",
            "install_dir": install_dir.display().to_string(),
        }),
    )
    .expect("status before install");
    assert_eq!(before["installed"], json!(false));
    assert_eq!(before["locale_check"]["pack_required"], json!(true));
    let msg = before["locale_check"]["message"]
        .as_str()
        .expect("missing-pack message");
    assert!(
        msg.contains(SCRIPT_PACK_ID) && msg.contains("Noto Sans Bengali"),
        "{msg}"
    );

    // Install: copies pack and loads faces into viewport TextSystem.
    let installed = handler(
        &mut world,
        &json!({
            "action": "install",
            "source_dir": source_dir.display().to_string(),
            "install_dir": install_dir.display().to_string(),
        }),
    )
    .expect("install pack");
    assert_eq!(installed["installed"], json!(true));
    assert!(installed["total_bytes"].as_u64().unwrap_or(0) > 1_000_000);

    // Viewport TextSystem now covers Bengali and Tamil without tofu.
    {
        let mut text = world.resource_mut::<TextSystem>();
        let bn = evaluate_locale_coverage(&mut text, "bn", None);
        assert!(
            bn.covered && bn.pack_installed && bn.missing_glyphs == 0,
            "{bn:?}"
        );
        let ta = evaluate_locale_coverage(&mut text, "ta", None);
        assert!(
            ta.covered && ta.pack_installed && ta.missing_glyphs == 0,
            "{ta:?}"
        );
    }

    // Uninstall removes the installed pack directory.
    let uninstalled = handler(
        &mut world,
        &json!({
            "action": "uninstall",
            "install_dir": install_dir.display().to_string(),
        }),
    )
    .expect("uninstall pack");
    assert_eq!(uninstalled["removed"], json!(true));
    assert_eq!(uninstalled["installed"], json!(false));
}
