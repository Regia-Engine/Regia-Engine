// SPDX-License-Identifier: MPL-2.0
//! `editor.font_subset` (ADR-16755): an agent makes a subset of a project font for a list of code points.

use regia_asset_pipeline::font_subset_fixture::tiny_font;

use super::*;

const FONT: &str = "assets/fonts/ui.ttf";

fn project_with_font(name: &str) -> PathBuf {
    let dir = fixture(name);
    std::fs::create_dir_all(dir.join("assets/fonts")).expect("dir");
    std::fs::write(dir.join(FONT), tiny_font()).expect("font");
    dir
}

#[test]
fn a_list_is_reported_first_and_written_when_asked() {
    let dir = project_with_font("font-subset-write");
    let mut world = world_with(&dir);
    let out = "assets/fonts/ui-list.ttf";

    let planned = call(
        &mut world,
        "editor.font_subset",
        json!({ "font": FONT, "codepoints": "U+007A,68" }),
    )
    .expect("reports");
    assert_eq!(planned["written"], Value::Null);
    assert_eq!(planned["font"]["mode"], "codepoints");
    assert_eq!(planned["font"]["path"], FONT);
    assert_eq!(planned["font"]["glyphs_kept"], 2, "`z` and glyph 0");
    assert_eq!(planned["font"]["missing"]["codepoints"], "h");
    assert!(!dir.join(out).exists(), "nothing is written without `out`");

    let written = call(
        &mut world,
        "editor.font_subset",
        json!({ "font": FONT, "codepoints": "U+007A", "out": out }),
    )
    .expect("writes");
    assert_eq!(written["written"], out);
    let bytes = std::fs::read(dir.join(out)).expect("the subset");
    assert_eq!(written["font"]["bytes_after"], bytes.len() as u64);
    assert!(bytes.len() < tiny_font().len());
    assert_eq!(
        std::fs::read(dir.join(FONT)).expect("font"),
        tiny_font(),
        "the source is untouched"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_existing_file_is_replaced_only_when_asked_and_the_source_never() {
    let dir = project_with_font("font-subset-overwrite");
    let mut world = world_with(&dir);
    write(&dir, "assets/fonts/taken.ttf", "mine");
    let mut ask = |out: &str, overwrite: bool| {
        call(
            &mut world,
            "editor.font_subset",
            json!({ "font": FONT, "codepoints": "7A", "out": out, "overwrite": overwrite }),
        )
    };
    let err = ask("assets/fonts/taken.ttf", false).expect_err("taken");
    assert_eq!(reason(&err), "font_subset_exists");
    assert_eq!(read(&dir, "assets/fonts/taken.ttf").as_deref(), Some("mine"));
    ask("assets/fonts/taken.ttf", true).expect("replaces");
    for same in [FONT, "assets/fonts/./ui.ttf"] {
        let err = ask(same, true).expect_err("the source");
        assert_eq!(reason(&err), "font_subset_bad_path", "{same}");
    }
    assert_eq!(std::fs::read(dir.join(FONT)).expect("font"), tiny_font());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn bad_requests_are_refused_with_their_codes_and_write_nothing() {
    let dir = project_with_font("font-subset-refuse");
    write(&dir, "assets/fonts/bad.ttf", "not a font");
    let mut world = world_with(&dir);
    let out = "assets/fonts/made.ttf";
    for (params, code) in [
        (
            json!({ "font": FONT, "codepoints": "44-41", "out": out }),
            "font_subset_bad_codepoints",
        ),
        (
            json!({ "font": FONT, "codepoints": "", "out": out }),
            "font_subset_bad_codepoints",
        ),
        (
            json!({ "font": "assets/fonts/bad.ttf", "codepoints": "41", "out": out }),
            "font_subset_not_a_font",
        ),
        (
            json!({ "font": FONT, "codepoints": "41", "out": "assets/fonts/made.txt" }),
            "font_subset_bad_path",
        ),
    ] {
        let err = call(&mut world, "editor.font_subset", params.clone()).expect_err("refused");
        assert_eq!(reason(&err), code, "{params}");
    }
    for params in [
        json!({ "font": "assets/fonts/none.ttf", "codepoints": "41" }),
        json!({ "font": "../ui.ttf", "codepoints": "41" }),
        json!({ "font": FONT, "codepoints": "41", "out": "../made.ttf" }),
        json!({ "font": FONT }),
        json!({ "codepoints": "41" }),
    ] {
        assert!(
            call(&mut world, "editor.font_subset", params.clone()).is_err(),
            "{params}"
        );
    }
    assert!(!dir.join(out).exists());
    let _ = std::fs::remove_dir_all(dir);
}
